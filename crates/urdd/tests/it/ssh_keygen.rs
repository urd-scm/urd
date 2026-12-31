//! The real `ssh-keygen` signs in: keys it makes, Ed25519 and ECDSA P-256, are added by the
//! command of the program, sign the challenge of the server with `ssh-keygen -Y sign`, and
//! get a token; an RSA key is refused. The keys are made in the test's scratch directory,
//! with no agent and no home of the user's: a test where `ssh-keygen` is missing says so,
//! and passes.

#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "these tests run ssh-keygen, and the program"
)]

use crate::common;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use common::signin::{challenge, sign_in_with};
use common::{Running, Scratch, folder_with, read_file, run, write_file};
use urd_env::RealEnv;
use urdd::Config;
use urdd::users::{self, UsersError};

/// `ssh-keygen`, found on the path; `None` if there is none.
fn ssh_keygen() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join("ssh-keygen"))
        .find(|program| program.is_file())
}

/// `program` run with `args` in `dir`, with an environment of its own: only the path, and
/// `dir` as its home, so that it reaches no agent and no key of the user's.
fn quiet(program: &Path, args: &[&str], dir: &Path) {
    let output = Command::new(program)
        .args(args)
        .current_dir(dir)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", dir)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{} {args:?}: {}",
        program.display(),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A key `name` made by `ssh-keygen` in `dir` with `args`, with no passphrase: the path of
/// its private half.
fn make_key(program: &Path, dir: &Path, name: &str, args: &[&str]) -> PathBuf {
    let file = dir.join(name);
    let mut all = vec!["-q", "-N", "", "-C", name, "-f", file.to_str().unwrap()];
    all.extend_from_slice(args);
    quiet(program, &all, dir);
    file
}

#[test]
fn keys_of_ssh_keygen_sign_in_with_its_signatures() {
    let Some(program) = ssh_keygen() else {
        eprintln!("skipped: there is no ssh-keygen on the path");
        return;
    };
    run(async {
        let env = RealEnv::new();
        let (scratch, dir) = folder_with(&Config::default(), &["mono"]).await;
        let keys = scratch.dir.join("keys");
        std::fs::create_dir_all(&keys).unwrap();
        users::add(&env, &dir, "ada", "urdd").await.unwrap();
        let running = Running::start_known(&dir).await;
        let client = running.bare_client("mono");
        for (name, args) in [
            ("ed25519", &["-t", "ed25519"][..]),
            ("ecdsa", &["-t", "ecdsa", "-b", "256"][..]),
        ] {
            let key = make_key(&program, &keys, name, args);
            let public = keys.join(format!("{name}.pub"));
            let line = users::read_public_key(&env, &public).await.unwrap();
            users::add_key(
                &env,
                &dir,
                "ada",
                &line,
                ["*".to_owned()].into(),
                None,
                "urdd",
            )
            .await
            .unwrap();
            let given = challenge(&client, "ada", &line).await.unwrap();
            let message = keys.join(format!("{name}.message"));
            write_file(
                &message,
                &common::keys::login_message(&given.address, "ada", &given.challenge),
            );
            quiet(
                &program,
                &[
                    "-Y",
                    "sign",
                    "-n",
                    "urd-login",
                    "-f",
                    key.to_str().unwrap(),
                    message.to_str().unwrap(),
                ],
                &keys,
            );
            let signature =
                String::from_utf8(read_file(&keys.join(format!("{name}.message.sig"))).unwrap())
                    .unwrap();
            let signed = sign_in_with(&client, "ada", &given.challenge, &signature)
                .await
                .unwrap();
            assert!(!signed.token.is_empty(), "{name}");
        }
        // An RSA key is refused, with the types accepted.
        make_key(&program, &keys, "rsa", &["-t", "rsa", "-b", "2048"]);
        let line = users::read_public_key(&env, &keys.join("rsa.pub"))
            .await
            .unwrap();
        match users::add_key(
            &env,
            &dir,
            "ada",
            &line,
            ["*".to_owned()].into(),
            None,
            "urdd",
        )
        .await
        {
            Err(UsersError::Invalid(why)) => {
                assert!(
                    why.contains("unsupported-key") && why.contains("ssh-ed25519"),
                    "{why}"
                );
            }
            other => panic!("{other:?}"),
        }
    });
}

#[test]
fn the_commands_of_the_program_manage_the_users() {
    let Some(program) = ssh_keygen() else {
        eprintln!("skipped: there is no ssh-keygen on the path");
        return;
    };
    let scratch = Scratch::new();
    let dir = scratch.dir.join("data");
    let urdd = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_urdd"))
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let said = (
            String::from_utf8(output.stdout).unwrap(),
            String::from_utf8(output.stderr).unwrap(),
        );
        (output.status.success(), said.0, said.1)
    };
    let folder = dir.to_str().unwrap();
    assert!(urdd(&["init", folder]).0);
    // Grants and scopes name repositories that are there.
    assert!(urdd(&["repo", "create", "mono", "--dir", folder]).0);
    let keys = scratch.dir.join("keys");
    std::fs::create_dir_all(&keys).unwrap();
    make_key(&program, &keys, "laptop", &["-t", "ed25519"]);
    let public = keys.join("laptop.pub");
    let (ok, out, err) = urdd(&["user", "add", "ada", "--dir", folder]);
    assert!(ok, "{err}");
    assert_eq!(out, "made the user ada\n");
    let (ok, out, err) = urdd(&[
        "user",
        "key",
        "add",
        "ada",
        public.to_str().unwrap(),
        "--scope",
        "mono",
        "--max-op",
        "write",
        "--dir",
        folder,
    ]);
    assert!(ok, "{err}");
    let fingerprint = out
        .strip_prefix("added the key ")
        .and_then(|rest| rest.strip_suffix(" to ada\n"))
        .unwrap()
        .to_owned();
    assert!(fingerprint.starts_with("SHA256:"), "{out}");
    let (ok, _, err) = urdd(&[
        "user", "grant", "ada", "--repo", "mono", "--op", "write", "--dir", folder,
    ]);
    assert!(ok, "{err}");
    let (ok, _, err) = urdd(&[
        "user", "grant", "ada", "--repo", "mono", "--op", "all", "--dir", folder,
    ]);
    assert!(!ok && err.contains("all"), "{err}");
    let (ok, out, _) = urdd(&["user", "show", "ada", "--dir", folder]);
    assert!(ok);
    assert!(out.starts_with("user ada\ngrant mono write\n"), "{out}");
    assert!(
        out.contains(&format!(
            "key {fingerprint} ssh-ed25519 \"laptop\" (scope mono, at most write, added by urdd"
        )),
        "{out}"
    );
    let (ok, out, _) = urdd(&["user", "list", "--dir", folder]);
    assert!(ok);
    assert_eq!(out, "ada\n");
    let (ok, _, err) = urdd(&[
        "user",
        "key",
        "remove",
        "ada",
        &fingerprint,
        "--dir",
        folder,
    ]);
    assert!(ok, "{err}");
    let (ok, _, err) = urdd(&[
        "user",
        "key",
        "remove",
        "ada",
        &fingerprint,
        "--dir",
        folder,
    ]);
    assert!(!ok && err.contains(&fingerprint), "{err}");
    let (ok, _, err) = urdd(&["user", "show", "bob", "--dir", folder]);
    assert!(!ok && err.contains("bob"), "{err}");
}
