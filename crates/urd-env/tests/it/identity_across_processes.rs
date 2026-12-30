//! What `urd_env::RealEnv` says of the machine and its files from one process to the next:
//! the test starts this test binary again, as other processes that report what they see,
//! and compares.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use urd_env::{Env, File, FileId, Fs, OpenOptions, RealEnv};

/// What starts each line that the other process reports.
const REPORT: &str = "urd-env identity:";

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut out, byte| {
        write!(out, "{byte:02x}").unwrap();
        out
    })
}

fn id_text(id: Option<FileId>) -> String {
    id.map_or_else(|| "none".to_owned(), |id| hex(&id.to_bytes()))
}

/// What this process sees: its boot, or why it has none, and the id of the file at `path`
/// by its name and through an open handle.
fn seen_here(path: &Path) -> Vec<String> {
    let env = RealEnv::new();
    let boot = match env.boot() {
        Ok(boot) => hex(&boot.to_bytes()),
        Err(err) => format!("none: {:?}", err.kind()),
    };
    let by_name = env.fs().metadata(path).unwrap().id;
    let file = env.fs().open(path, &OpenOptions::read_only()).unwrap();
    let by_handle = file.metadata().unwrap().id;
    vec![
        format!("boot {boot}"),
        format!("id by name {}", id_text(by_name)),
        format!("id by handle {}", id_text(by_handle)),
    ]
}

#[test]
#[ignore = "run by the tests across processes, in another process"]
fn report_identity() {
    let path = PathBuf::from(std::env::var_os("URD_ENV_ID_PATH").unwrap());
    let mut out = std::io::stdout();
    for line in seen_here(&path) {
        writeln!(out, "{REPORT} {line}").unwrap();
    }
    out.flush().unwrap();
}

/// The name the test harness knows the test `name` of this file by: its path in the test
/// program, whose modules the files are.
fn test_path(name: &str) -> String {
    let module = module_path!()
        .split_once("::")
        .map_or("", |(_, module)| module);
    format!("{module}::{name}")
}

/// What another process, this test binary running [`report_identity`], sees of `path`.
#[allow(
    clippy::disallowed_methods,
    reason = "the test compares what two processes see, so it starts one"
)]
fn seen_in_another_process(path: &Path) -> Vec<String> {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &test_path("report_identity"),
            "--ignored",
            "--nocapture",
        ])
        .env("URD_ENV_ID_PATH", path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    // The test harness may print on the same line before the test does.
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .filter_map(|line| line.split_once(REPORT))
        .map(|(_, seen)| seen.trim().to_owned())
        .collect()
}

#[test]
fn processes_one_after_the_other_see_the_same_boot_and_the_same_file() {
    let env = RealEnv::new();
    let dir = std::env::temp_dir().join(format!("urd-env-ids-{:016x}", env.random_u64().unwrap()));
    env.fs().create_dir_all(&dir).unwrap();
    let (path, renamed) = (dir.join("file"), dir.join("renamed"));
    let file = env.fs().open(&path, &OpenOptions::create_new()).unwrap();
    file.write_all_at(b"content", 0).unwrap();
    drop(file);

    let here = seen_here(&path);
    assert_eq!(here.len(), 3);
    assert_eq!(seen_in_another_process(&path), here, "another process");
    // Written and renamed in between: still the same file.
    let file = env.fs().open(&path, &OpenOptions::read_write()).unwrap();
    file.write_all_at(b"more", 7).unwrap();
    drop(file);
    env.fs().rename(&path, &renamed).unwrap();
    assert_eq!(
        seen_in_another_process(&renamed),
        here,
        "a process after it"
    );

    env.fs().remove_file(&renamed).unwrap();
    env.fs().remove_dir(&dir).unwrap();
}
