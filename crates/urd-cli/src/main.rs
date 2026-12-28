//! The `urd` program: gathers what the process was given, and hands it to the library.
//!
//! This is the only code of the crate that reads the process: its arguments, its variables,
//! its working directory and its standard streams. Everything else is in the library, so
//! that tests run it in process.

use std::collections::BTreeMap;
use std::io::{self, IsTerminal};
use std::process::ExitCode;

use urd_cli::{Call, Failure, Stdin, cli};
use urd_env::RealEnv;

fn main() -> ExitCode {
    // Started as a worker of the merge by syntax trees of its daemon's moves, the process
    // is that and nothing else, from here: before a runtime or a thread starts.
    urd_node::run_syntax_worker_if_asked();
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    // A name that is not Unicode can't be one that urd reads.
    let vars: BTreeMap<_, _> = std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value)))
        .collect();
    let stdout = io::stdout();
    let stdout_is_terminal = stdout.is_terminal();
    let mut out = io::BufWriter::new(stdout.lock());
    let stderr = io::stderr();
    let stderr_is_terminal = stderr.is_terminal();
    let mut err = stderr.lock();
    #[allow(
        clippy::disallowed_methods,
        reason = "the program reads its working directory here, once, for the library"
    )]
    let cwd = std::env::current_dir();
    // An import and an export work on several threads at once; every other command on one,
    // which starts faster.
    let runtime = if urd_cli::wants_threads(&args) {
        tokio::runtime::Builder::new_multi_thread()
    } else {
        tokio::runtime::Builder::new_current_thread()
    }
    .enable_all()
    .build();
    let exit = match (cwd, runtime) {
        (Ok(cwd), Ok(runtime)) => {
            let call = Call {
                args,
                cwd,
                vars,
                stdout_is_terminal,
                stderr_is_terminal,
                utc_offset: utc_offset_minutes,
                stdin: Stdin::new(|| Box::new(io::stdin())),
            };
            runtime.block_on(urd_cli::run(RealEnv::new(), call, &mut out, &mut err))
        }
        (Err(error), _) => urd_cli::report(
            &Failure::io("can't read the working directory", None, &error),
            cli::json_requested(&args),
            &mut out,
            &mut err,
        ),
        (_, Err(error)) => urd_cli::report(
            &Failure::io("can't start", None, &error),
            cli::json_requested(&args),
            &mut out,
            &mut err,
        ),
    };
    ExitCode::from(exit.code())
}

/// The offset of the local time zone from UTC now, in whole minutes, east positive: as the
/// variable `TZ` says if it is set, else as the system is set. `None` if neither names a
/// zone this program can read.
fn utc_offset_minutes() -> Option<i16> {
    let zone = jiff::tz::TimeZone::try_system().ok()?;
    let seconds = zone.to_offset(jiff::Timestamp::now()).seconds();
    i16::try_from(seconds / 60).ok()
}
