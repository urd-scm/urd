//! The administrator's settings, `/etc/urd/privhelper.toml`: the few lines it takes, and the
//! file's owner and modes, which must keep it root's to write.

#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "tests and their helpers, which may panic on a failure"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "the tests write the settings in files of their own"
)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use urd_privhelper::config::{ConfigError, Settings, parse, read};

#[test]
fn nothing_said_allows_nothing() {
    assert_eq!(parse("").unwrap(), Settings::default());
    assert!(!Settings::default().allow_root);
    assert_eq!(
        parse("# Urd's privileged helper\n\n   \n").unwrap(),
        Settings::default()
    );
}

#[test]
fn allow_root_is_true_or_false() {
    assert!(parse("allow_root = true\n").unwrap().allow_root);
    assert!(parse("allow_root=true").unwrap().allow_root);
    assert!(
        parse("  allow_root   =   true   # for docker\n")
            .unwrap()
            .allow_root
    );
    assert!(!parse("allow_root = false\n").unwrap().allow_root);
}

#[test]
fn anything_else_is_refused_with_its_line() {
    for (text, line) in [
        ("allow_root = yes\n", 1),
        ("allow_root = \"true\"\n", 1),
        ("allow_root = 1\n", 1),
        ("allow_root\n", 1),
        ("# fine\nallow_other = true\n", 2),
        ("allow_root = true\nallow_root = false\n", 2),
        ("[helper]\nallow_root = true\n", 1),
        ("allow_root = true false\n", 1),
        ("= true\n", 1),
    ] {
        match parse(text) {
            Err(ConfigError::Line { line: at, .. }) => assert_eq!(at, line, "{text:?}"),
            other => panic!("{text:?}: {other:?}"),
        }
    }
}

/// A folder of its own for each test.
fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("privhelper-config")
        .join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn no_file_is_nothing_allowed() {
    let dir = scratch("missing");
    assert_eq!(read(&dir.join("privhelper.toml")).unwrap(), None);
}

#[test]
fn a_file_root_does_not_own_is_refused() {
    if rustix::process::geteuid().is_root() {
        return;
    }
    let dir = scratch("not-root");
    let file = dir.join("privhelper.toml");
    fs::write(&file, "allow_root = true\n").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(matches!(read(&file), Err(ConfigError::Unsafe(_))));
    // Nor through a link.
    std::os::unix::fs::symlink("/etc/hostname", dir.join("link")).unwrap();
    assert!(matches!(
        read(&dir.join("link")),
        Err(ConfigError::Unsafe(_))
    ));
    // Nor a folder.
    assert!(matches!(read(&dir), Err(ConfigError::Unsafe(_))));
}

#[test]
fn a_file_of_root_s_is_read() {
    // A file root owns that no one else may write: its owner and modes pass, and its text
    // is read (a host name is not a setting).
    let hostname = Path::new("/etc/hostname");
    let Ok(meta) = fs::metadata(hostname) else {
        return;
    };
    if std::os::unix::fs::MetadataExt::uid(&meta) != 0 || meta.permissions().mode() & 0o022 != 0
    {
        return;
    }
    assert!(matches!(read(hostname), Err(ConfigError::Line { .. })));
}
