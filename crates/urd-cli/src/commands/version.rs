//! `urd version`: the version of the program.

use std::io;

use serde::Serialize;
use urd_env::Env;

use crate::context::Context;
use crate::failure::Failure;
use crate::output::{Answer, Document};

/// The answer of `urd version`, and of `urd --version`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Version {
    /// The version of the program, as `0.1.0`.
    pub version: &'static str,
}

impl Document for Version {
    const SCHEMA: &'static str = "urd.version.v1";
}

impl Answer for Version {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        writeln!(out, "urd {}", self.version)
    }
}

/// Runs `urd version`. It needs nothing of its call, and never fails.
///
/// # Errors
///
/// None.
#[allow(
    clippy::unused_async,
    reason = "every command has the same shape, whether it waits or not"
)]
pub async fn run<E: Env>(_context: &mut Context<E>) -> Result<Version, Failure> {
    Ok(Version {
        version: env!("CARGO_PKG_VERSION"),
    })
}
