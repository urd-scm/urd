//! The `urd` program: gathers what the process was given, and hands it to the library.
//!
//! This is the only code of the crate that reads the process: its arguments, its variables,
//! its working directory and its standard streams. Everything else is in the library, so
//! that tests run it in process.

use std::collections::BTreeMap;
use std::io::{self, IsTerminal};
use std::process::ExitCode;

use urd_cli::{Call, Failure, cli};
use urd_env::RealEnv;

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    // A name that is not Unicode can't be one that urd reads.
    let vars: BTreeMap<_, _> = std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value)))
        .collect();
    let stdout = io::stdout();
    let stdout_is_terminal = stdout.is_terminal();
    let mut out = io::BufWriter::new(stdout.lock());
    let mut err = io::stderr().lock();
    #[allow(
        clippy::disallowed_methods,
        reason = "the program reads its working directory here, once, for the library"
    )]
    let cwd = std::env::current_dir();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    let exit = match (cwd, runtime) {
        (Ok(cwd), Ok(runtime)) => {
            let call = Call {
                args,
                cwd,
                vars,
                stdout_is_terminal,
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
