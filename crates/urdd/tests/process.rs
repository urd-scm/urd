//! The program itself: `urdd init`, `urdd repo create` on the folder, `urdd serve`, `urdd
//! repo list` through the server, and a stop on SIGTERM that lets the server end cleanly.

#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "these tests run the program, and signal it by the id of the process they started"
)]

mod common;

use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;

use common::{Scratch, raw, read_file, run};
use urd_env::{Env, Fs, RealEnv};

/// The program, with `args`, to its end.
fn urdd(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_urdd"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

/// The port of the repositories of the server of `dir`, once the server says it serves.
fn serving_port(dir: &Path, server: &mut Child) -> u16 {
    for _ in 0..1000 {
        assert!(
            server.try_wait().unwrap().is_none(),
            "the server ended before it served"
        );
        if let Ok(text) = read_file(&dir.join("serving")) {
            let text = String::from_utf8(text).unwrap();
            if let Some(port) = text
                .lines()
                .find_map(|line| line.strip_prefix("listen = "))
                .and_then(|value| value.trim_matches('"').rsplit(':').next())
                .and_then(|port| port.parse().ok())
            {
                return port;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("the server never said it served");
}

/// Sends SIGTERM to `child`, a process this test started, and waits for its end.
fn terminate(child: Child) -> Output {
    let pid = child.id().to_string();
    let sent = Command::new("kill").args(["-TERM", &pid]).status().unwrap();
    assert!(sent.success());
    child.wait_with_output().unwrap()
}

#[test]
fn the_program_serves_a_folder_and_stops_on_sigterm() {
    let scratch = Scratch::new();
    let dir = scratch.dir.join("data");
    let dir_arg = dir.to_str().unwrap();
    let made = urdd(&[
        "init",
        dir_arg,
        "--listen",
        "127.0.0.1:0",
        "--admin",
        "127.0.0.1:0",
    ]);
    assert!(made.status.success(), "{made:?}");
    let created = urdd(&["repo", "create", "mono", "--dir", dir_arg]);
    assert!(created.status.success(), "{created:?}");
    assert!(String::from_utf8_lossy(&created.stdout).contains("mono"));

    let mut server = Command::new(env!("CARGO_BIN_EXE_urdd"))
        .args(["serve", dir_arg])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let port = serving_port(&dir, &mut server);
    let health = run(raw(
        port,
        b"GET /healthz HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n",
        Duration::from_secs(10),
    ));
    assert!(health.starts_with("HTTP/1.1 200"), "{health}");
    // Through the server, which makes it at once.
    let created = urdd(&["repo", "create", "team/web", "--dir", dir_arg]);
    assert!(created.status.success(), "{created:?}");
    let listed = urdd(&["repo", "list", "--dir", dir_arg]);
    assert!(listed.status.success(), "{listed:?}");
    assert_eq!(String::from_utf8_lossy(&listed.stdout), "mono\nteam/web\n");
    // A second server of the folder is refused.
    let second = urdd(&["serve", dir_arg]);
    assert!(!second.status.success());
    assert!(
        String::from_utf8_lossy(&second.stderr).contains("urdd:"),
        "{second:?}"
    );

    let stopped = terminate(server);
    let log = String::from_utf8_lossy(&stopped.stderr);
    assert!(stopped.status.success(), "{stopped:?}\n{log}");
    assert!(log.contains("stopped"), "{log}");
    assert!(
        RealEnv::new().fs().metadata(&dir.join("serving")).is_err(),
        "the server left its address behind"
    );
    // Once it stopped, the commands work on the folder.
    let listed = urdd(&["repo", "list", "--dir", dir_arg]);
    assert_eq!(String::from_utf8_lossy(&listed.stdout), "mono\nteam/web\n");
}

#[test]
fn the_program_refuses_plain_http_to_the_network() {
    let scratch = Scratch::new();
    let dir = scratch.dir.join("data");
    let dir_arg = dir.to_str().unwrap();
    let made = urdd(&["init", dir_arg, "--listen", "0.0.0.0:0"]);
    assert!(made.status.success(), "{made:?}");
    let refused = urdd(&["serve", dir_arg]);
    assert_eq!(refused.status.code(), Some(1));
    let error = String::from_utf8_lossy(&refused.stderr);
    assert!(error.contains("--insecure-plain"), "{error}");
}
