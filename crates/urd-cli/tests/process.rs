//! The library never reads the process: everything it knows of it comes in the `Call`. Only
//! the binary's `main.rs` may name what reads the process.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]
#![allow(
    clippy::disallowed_methods,
    reason = "the test reads the crate's own sources, outside any simulation"
)]

use std::path::{Path, PathBuf};

/// What reads or ends the process, or writes to its streams behind the caller's back.
const FORBIDDEN: &[&str] = &[
    "std::env",
    "env::var",
    "env::args",
    "vars_os",
    "args_os",
    "current_dir",
    "temp_dir",
    "home_dir",
    "std::process",
    "process::exit",
    "println!",
    "print!",
    "eprintln!",
    "eprint!",
    "dbg!",
    "stdout()",
    "stderr()",
    "stdin()",
    "SystemTime::now",
    "Instant::now",
    "std::fs",
    "std::thread",
];

/// The source files under `dir`, but `main.rs`.
fn sources(dir: &Path, files: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            sources(&path, files);
        } else if path.extension().is_some_and(|ext| ext == "rs")
            && path.file_name().is_some_and(|name| name != "main.rs")
        {
            files.push(path);
        }
    }
}

#[test]
fn the_library_names_nothing_that_reads_the_process() {
    let mut files = Vec::new();
    sources(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut files,
    );
    assert!(files.len() > 5, "{files:?}");
    let mut found = Vec::new();
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        for (number, line) in text.lines().enumerate() {
            // Comments may name them, to say they are not used.
            if line.trim_start().starts_with("//") {
                continue;
            }
            for name in FORBIDDEN {
                if line.contains(name) {
                    found.push(format!("{}:{}: {name}", file.display(), number + 1));
                }
            }
        }
    }
    assert!(found.is_empty(), "{found:#?}");
}
