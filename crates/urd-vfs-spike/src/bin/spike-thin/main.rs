//! The core mounted through a thin layer of our own over `/dev/fuse`, with no FUSE crate:
//! the kernel's protocol written out by hand ([`abi`]), mounting through `fusermount3`
//! ([`mount`]), and worker threads that each read their own clone of the device
//! ([`session`]).

mod abi;
mod mount;
mod session;

use std::io;
use std::process::ExitCode;
use std::sync::Arc;

use urd_vfs_spike::control::{self, Args};

use crate::session::{Notifier, Passthrough, Shared};

fn run(args: &Args) -> io::Result<()> {
    let fs = args.filesystem()?;
    let (mut mount, session) = mount::mount(&args.mount, "ro,default_permissions,fsname=urd-spike,subtype=thin")?;
    // From here on, dropping `mount` unmounts, whichever way this function ends.
    let session = Arc::new(session);
    let negotiated = session::init(&session, args.passthrough)?;
    let shared = Arc::new(Shared {
        fs: fs.clone(),
        session: session.clone(),
        keep_cache: args.keep_cache,
        negotiated,
        pt: Passthrough::default(),
    });
    let workers = session::spawn(&shared, args.threads)?;
    let cache = Notifier {
        fd: session,
        minor: negotiated.minor,
    };
    let ready = format!(
        "layer=thin threads={} passthrough_wanted={}",
        args.threads, args.passthrough
    );
    let served = control::serve(&fs, &cache, &ready, &|| shared.stats());
    // Unmounting ends the connection: every worker's read then fails with ENODEV. A busy
    // mount is only detached, and its workers end when this process exits.
    if mount.unmount() {
        for worker in workers {
            if worker.join().is_err() {
                eprintln!("spike-thin: a worker panicked");
            }
        }
    }
    served
}

fn main() -> ExitCode {
    let args = match Args::parse() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("spike-thin: {e}");
            return ExitCode::from(2);
        }
    };
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("spike-thin: {e}");
            ExitCode::FAILURE
        }
    }
}
