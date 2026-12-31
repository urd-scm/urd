//! `urd login` with an SSH key, against a server on the loopback: a key file or a key of the
//! agent signs the server's challenge with the real `ssh-keygen`, and the token it gets
//! works; the user of the last sign-in is remembered, and never guessed; keys of other types
//! are passed over or refused; a token about to expire is renewed by itself when that asks
//! nothing of anyone, and kept when it would; `urd key add` adds a key with the proof of
//! another, `urd key list` lists them with their caps, and `urd key remove` removes a lost
//! key with the proof of another.
//!
//! The keys are made in the test's scratch directory, and the agent is one of the test's own,
//! on a socket there: neither the user's keys nor the user's agent are ever reached. A test
//! where OpenSSH's programs are missing says so, and passes. No token is ever printed.

#![allow(
    clippy::disallowed_methods,
    reason = "these tests run ssh-keygen, ssh-add and an agent of their own"
)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{BufRead as _, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;
use urd_auth::Op;
use urd_auth::ssh::KeyLine;
use urd_cli::Exit;
use urd_env::RealEnv;
use urdd::users::{self, Access};

use super::common::{on_loopback, person, urd};
use super::server::Running;
use crate::support::{Ran, mkdir, write};

/// A person's variables.
type Vars = BTreeMap<String, OsString>;

/// The program `name` of OpenSSH, found on the path; `None` if there is none.
fn tool(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|program| program.is_file())
}

/// Whether the programs of OpenSSH the tests run are there; if not, says which is missing.
fn openssh() -> bool {
    for name in ["ssh-keygen", "ssh-agent", "ssh-add"] {
        if tool(name).is_none() {
            eprintln!("skipped: there is no {name} on the path");
            return false;
        }
    }
    true
}

/// Runs the program `name` with `args`, with only the path, `home` as its home, and the
/// agent's socket `agent` if one is given: never the user's own.
fn quiet(name: &str, args: &[&str], home: &Path, agent: Option<&Path>) {
    let mut command = Command::new(tool(name).unwrap());
    command
        .args(args)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home)
        .stdin(Stdio::null());
    if let Some(agent) = agent {
        command.env("SSH_AUTH_SOCK", agent);
    }
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{name} {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A key `name` made in `dir` with `args`, with the passphrase `passphrase`: the path of its
/// private half.
fn make_key(dir: &Path, name: &str, args: &[&str], passphrase: &str) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let file = dir.join(name);
    let mut all = vec![
        "-q",
        "-N",
        passphrase,
        "-C",
        name,
        "-f",
        file.to_str().unwrap(),
    ];
    all.extend_from_slice(args);
    quiet("ssh-keygen", &all, dir, None);
    file
}

/// The public key of the private key `file`, from the file beside it.
fn public_of(file: &Path) -> KeyLine {
    let text = std::fs::read_to_string(format!("{}.pub", file.display())).unwrap();
    text.trim_end().parse().unwrap()
}

/// An agent of the test's own, on a socket in `dir`, until it is dropped.
struct Agent {
    child: Child,
    socket: PathBuf,
}

impl Agent {
    /// Starts it, and waits until it listens: it says so on its standard output.
    fn start(dir: &Path) -> Self {
        std::fs::create_dir_all(dir).unwrap();
        let socket = dir.join("agent.sock");
        let mut child = Command::new(tool("ssh-agent").unwrap())
            .args(["-D", "-a"])
            .arg(&socket)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert!(line.contains("SSH_AUTH_SOCK"), "{line}");
        Self { child, socket }
    }

    /// Adds the private key `file`.
    fn add(&self, file: &Path, home: &Path) {
        quiet(
            "ssh-add",
            &["-q", file.to_str().unwrap()],
            home,
            Some(&self.socket),
        );
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The variables of a person whose home is `home`, with the path, and the agent `agent` if
/// one is given.
fn someone(home: &Path, agent: Option<&Agent>) -> Vars {
    std::fs::create_dir_all(home).unwrap();
    let mut vars = person(home, false);
    vars.insert(
        "PATH".to_owned(),
        std::env::var_os("PATH").unwrap_or_default(),
    );
    vars.insert("HOME".to_owned(), home.as_os_str().to_owned());
    if let Some(agent) = agent {
        vars.insert(
            "SSH_AUTH_SOCK".to_owned(),
            agent.socket.as_os_str().to_owned(),
        );
    }
    vars
}

/// Makes the user `name` on the server, who writes the repository, with the keys `keys`.
async fn user_with(server: &Running, name: &str, keys: &[&KeyLine]) {
    let env = RealEnv::new();
    users::add(&env, &server.dir, name, "urdd").await.unwrap();
    users::grant(
        &env,
        &server.dir,
        name,
        "mono",
        Access::Op(Op::Write),
        "urdd",
    )
    .await
    .unwrap();
    for key in keys {
        users::add_key(
            &env,
            &server.dir,
            name,
            &key.to_string(),
            ["*".to_owned()].into(),
            None,
            "urdd",
        )
        .await
        .unwrap();
    }
}

/// The JSON document of a run that worked.
fn doc(ran: &Ran) -> Value {
    assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
    serde_json::from_str(&ran.out).unwrap()
}

/// The code of a run that failed, and its details.
fn failed(ran: &Ran) -> (String, Value) {
    assert_ne!(ran.exit, Exit::Ok, "{ran:?}");
    let doc: Value = serde_json::from_str(&ran.out).unwrap();
    (
        doc["code"].as_str().unwrap().to_owned(),
        doc["details"].clone(),
    )
}

/// The token kept in `home` for the server, never shown.
fn kept_token(home: &Path) -> String {
    let text = std::fs::read_to_string(home.join("tokens.toml")).unwrap();
    let line = text
        .lines()
        .find(|line| line.contains("127.0.0.1"))
        .unwrap();
    line.split_once(" = ").unwrap().1.to_owned()
}

/// A commit through the server with the token kept in `home`: whether it worked.
async fn commits(server: &Running, cwd: &Path, vars: &Vars, n: u32) -> Ran {
    let file = cwd.join(format!("file-{n}.txt"));
    write(&RealEnv::new(), &file, format!("{n}\n").as_bytes()).await;
    let put = format!("f{n}.txt={}", file.display());
    let url = server.url();
    let line = [
        "commit-files",
        "--url",
        &url,
        "--workspace",
        "signed",
        "-m",
        "signed in",
        "--put",
        &put,
    ];
    urd(&RealEnv::new(), cwd, vars, &line).await
}

/// Now, in seconds since 1970.
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// Sets when the token of the last sign-in kept in `home` expires to now, as if it were
/// about to.
fn expire_soon(home: &Path) {
    let file = home.join("logins.toml");
    let text = std::fs::read_to_string(&file).unwrap();
    let changed: Vec<String> = text
        .lines()
        .map(|line| {
            if line.starts_with("expires = ") {
                format!("expires = {}", now())
            } else {
                line.to_owned()
            }
        })
        .collect();
    std::fs::write(&file, changed.join("\n") + "\n").unwrap();
}

#[test]
fn a_key_file_signs_in_and_its_token_works() {
    if !openssh() {
        return;
    }
    on_loopback(|env, root, server| async move {
        mkdir(&env, &root).await;
        let key = make_key(&root.join("keys"), "ada", &["-t", "ed25519"], "");
        let public = public_of(&key);
        user_with(&server, "ada", &[&public]).await;
        let home = root.join("home");
        let vars = someone(&home, None);
        let url = server.url();
        let key_arg = key.to_str().unwrap();
        // No token yet: the server refuses.
        assert_ne!(commits(&server, &root, &vars, 0).await.exit, Exit::Ok);
        let line = ["login", &url, "--user", "ada", "--key", key_arg, "--json"];
        let signed = doc(&urd(&env, &root, &vars, &line).await);
        assert_eq!(signed["schema"], "urd.login.v1");
        assert_eq!(signed["user"], "ada");
        assert_eq!(signed["key"], public.key.fingerprint());
        let expires = signed["expires"].as_u64().unwrap();
        assert!(
            expires > now() + 7 * 3600 && expires <= now() + 8 * 3600 + 5,
            "{expires}"
        );
        assert!(!signed.to_string().contains(&kept_token(&home)));
        let ran = commits(&server, &root, &vars, 1).await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        // Again, with neither the user nor the key: those of the last sign-in.
        let first = kept_token(&home);
        let again = doc(&urd(&env, &root, &vars, &["login", &url, "--json"]).await);
        assert_eq!(again["user"], "ada");
        assert_eq!(again["key"], public.key.fingerprint());
        assert!(
            kept_token(&home) != first,
            "a new sign-in keeps a new token"
        );
        // The public key given in place of the private one signs with the file beside it.
        let pub_arg = format!("{key_arg}.pub");
        let line = ["login", &url, "--key", &pub_arg, "--json"];
        assert_eq!(doc(&urd(&env, &root, &vars, &line).await)["user"], "ada");
    });
}

#[test]
fn the_keys_of_a_private_agent_sign_in_and_other_types_are_passed_over() {
    if !openssh() {
        return;
    }
    on_loopback(|env, root, server| async move {
        mkdir(&env, &root).await;
        let keys = root.join("keys");
        let rsa = make_key(&keys, "old", &["-t", "rsa", "-b", "2048"], "");
        let ecdsa = make_key(&keys, "ada", &["-t", "ecdsa", "-b", "256"], "");
        let public = public_of(&ecdsa);
        user_with(&server, "ada", &[&public]).await;
        let agent = Agent::start(&root.join("agent"));
        agent.add(&rsa, &keys);
        agent.add(&ecdsa, &keys);
        // The private keys are gone: only the agent signs.
        std::fs::remove_file(&rsa).unwrap();
        std::fs::remove_file(&ecdsa).unwrap();
        let home = root.join("home");
        let vars = someone(&home, Some(&agent));
        let url = server.url();
        let ran = urd(
            &env,
            &root,
            &vars,
            &["login", &url, "--user", "ada", "--json"],
        )
        .await;
        let signed = doc(&ran);
        assert_eq!(signed["key"], public.key.fingerprint());
        assert!(ran.err.contains("ssh-rsa"), "{ran:?}");
        let ran = commits(&server, &root, &vars, 1).await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
    });
}

#[test]
fn a_sign_in_wants_a_user_and_a_key_of_the_server_and_of_a_type_that_signs() {
    if !openssh() {
        return;
    }
    on_loopback(|env, root, server| async move {
        mkdir(&env, &root).await;
        let keys = root.join("keys");
        let held = make_key(&keys, "held", &["-t", "ed25519"], "");
        let other = make_key(&keys, "other", &["-t", "ed25519"], "");
        let rsa = make_key(&keys, "rsa", &["-t", "rsa", "-b", "2048"], "");
        user_with(&server, "ada", &[&public_of(&held)]).await;
        let home = root.join("home");
        let vars = someone(&home, None);
        let url = server.url();
        // No user given, none signed in before: never guessed.
        let line = ["login", &url, "--key", held.to_str().unwrap(), "--json"];
        let (code, details) = failed(&urd(&env, &root, &vars, &line).await);
        assert_eq!(
            (code.as_str(), &details["problem"]),
            ("usage", &"missing-argument".into())
        );
        // A key the server does not hold for the user.
        let line = [
            "login",
            &url,
            "--user",
            "ada",
            "--key",
            other.to_str().unwrap(),
            "--json",
        ];
        let (code, _) = failed(&urd(&env, &root, &vars, &line).await);
        assert_eq!(code, "unauthenticated");
        // A user the server does not have: the same answer.
        let line = [
            "login",
            &url,
            "--user",
            "bob",
            "--key",
            held.to_str().unwrap(),
            "--json",
        ];
        let (code, _) = failed(&urd(&env, &root, &vars, &line).await);
        assert_eq!(code, "unauthenticated");
        // An RSA key does not sign in.
        let line = [
            "login",
            &url,
            "--user",
            "ada",
            "--key",
            rsa.to_str().unwrap(),
            "--json",
        ];
        let (code, details) = failed(&urd(&env, &root, &vars, &line).await);
        assert_eq!(
            (code.as_str(), &details["problem"]),
            ("cannot-sign", &"unsupported-key".into())
        );
        // No key given, none in the home, no agent.
        let line = ["login", &url, "--user", "ada", "--json"];
        let (code, details) = failed(&urd(&env, &root, &vars, &line).await);
        assert_eq!(
            (code.as_str(), &details["problem"]),
            ("cannot-sign", &"no-key".into())
        );
        // The keys of the home's `.ssh` are tried when none is given.
        let dot_ssh = home.join(".ssh");
        std::fs::create_dir_all(&dot_ssh).unwrap();
        for suffix in ["", ".pub"] {
            std::fs::copy(
                format!("{}{suffix}", held.display()),
                dot_ssh.join(format!("id_ed25519{suffix}")),
            )
            .unwrap();
        }
        let signed = doc(&urd(&env, &root, &vars, &line).await);
        assert_eq!(signed["key"], public_of(&held).key.fingerprint());
        // Nothing failed shows a token.
        assert!(
            !std::fs::read_to_string(home.join("logins.toml"))
                .unwrap()
                .contains(&kept_token(&home))
        );
    });
}

#[test]
fn a_token_about_to_expire_is_renewed_by_itself_when_that_asks_nothing() {
    if !openssh() {
        return;
    }
    on_loopback(|env, root, server| async move {
        mkdir(&env, &root).await;
        let keys = root.join("keys");
        let file_key = make_key(&keys, "file", &["-t", "ed25519"], "");
        let agent_key = make_key(&keys, "agent", &["-t", "ecdsa", "-b", "256"], "");
        let locked = make_key(&keys, "locked", &["-t", "ed25519"], "a passphrase");
        let held = [
            &public_of(&file_key),
            &public_of(&agent_key),
            &public_of(&locked),
        ];
        user_with(&server, "ada", &held).await;
        let url = server.url();
        // A key file with no passphrase.
        let home = root.join("home");
        let vars = someone(&home, None);
        let line = [
            "login",
            &url,
            "--user",
            "ada",
            "--key",
            file_key.to_str().unwrap(),
        ];
        assert_eq!(urd(&env, &root, &vars, &line).await.exit, Exit::Ok);
        let first = kept_token(&home);
        // Not about to expire: kept as it is.
        assert_eq!(commits(&server, &root, &vars, 1).await.exit, Exit::Ok);
        assert!(
            kept_token(&home) == first,
            "a token far from its end is kept"
        );
        expire_soon(&home);
        let ran = commits(&server, &root, &vars, 2).await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        assert!(kept_token(&home) != first, "the token was not renewed");
        let record = std::fs::read_to_string(home.join("logins.toml")).unwrap();
        assert!(
            !record.contains(&format!("expires = {}", now())),
            "{record}"
        );
        // A key of the agent.
        let agent = Agent::start(&root.join("agent"));
        agent.add(&agent_key, &keys);
        std::fs::remove_file(&agent_key).unwrap();
        let home = root.join("home-agent");
        let vars = someone(&home, Some(&agent));
        let line = ["login", &url, "--user", "ada"];
        assert_eq!(urd(&env, &root, &vars, &line).await.exit, Exit::Ok);
        let first = kept_token(&home);
        expire_soon(&home);
        assert_eq!(commits(&server, &root, &vars, 3).await.exit, Exit::Ok);
        assert!(kept_token(&home) != first, "the token was not renewed");
        // A key file with a passphrase: nobody is asked, and the token kept stays.
        let home = root.join("home-locked");
        let vars = someone(&home, None);
        let line = [
            "login",
            &url,
            "--user",
            "ada",
            "--key",
            file_key.to_str().unwrap(),
        ];
        assert_eq!(urd(&env, &root, &vars, &line).await.exit, Exit::Ok);
        let record = home.join("logins.toml");
        let text = std::fs::read_to_string(&record).unwrap();
        let text = text
            .replace(
                &file_key.display().to_string(),
                &locked.display().to_string(),
            )
            .replace(
                &public_of(&file_key).to_string(),
                &public_of(&locked).to_string(),
            );
        std::fs::write(&record, text).unwrap();
        expire_soon(&home);
        let first = kept_token(&home);
        assert_eq!(commits(&server, &root, &vars, 4).await.exit, Exit::Ok);
        assert!(kept_token(&home) == first, "a key that asks was used");
    });
}

#[test]
fn a_user_adds_a_key_with_the_proof_of_another_and_lists_them() {
    if !openssh() {
        return;
    }
    on_loopback(|env, root, server| async move {
        mkdir(&env, &root).await;
        let keys = root.join("keys");
        let first = make_key(&keys, "laptop", &["-t", "ed25519"], "");
        let second = make_key(&keys, "desktop", &["-t", "ecdsa", "-b", "256"], "");
        user_with(&server, "ada", &[&public_of(&first)]).await;
        let home = root.join("home");
        let vars = someone(&home, None);
        let url = server.url();
        let line = [
            "login",
            &url,
            "--user",
            "ada",
            "--key",
            first.to_str().unwrap(),
        ];
        assert_eq!(urd(&env, &root, &vars, &line).await.exit, Exit::Ok);
        let pub_file = format!("{}.pub", second.display());
        let added = doc(&urd(
            &env,
            &root,
            &vars,
            &["key", "add", &url, &pub_file, "--json"],
        )
        .await);
        assert_eq!(added["schema"], "urd.key-add.v1");
        assert_eq!(
            added["key"]["fingerprint"],
            public_of(&second).key.fingerprint()
        );
        assert_eq!(added["key"]["scope"], serde_json::json!(["*"]));
        assert_eq!(added["key"]["max_op"], Value::Null);
        assert_eq!(added["key"]["added_by"], "ada");
        let listed = doc(&urd(&env, &root, &vars, &["key", "list", &url, "--json"]).await);
        assert_eq!(listed["schema"], "urd.key-list.v1");
        assert_eq!(listed["user"], "ada");
        let fingerprints: Vec<&str> = listed["keys"]
            .as_array()
            .unwrap()
            .iter()
            .map(|key| key["fingerprint"].as_str().unwrap())
            .collect();
        assert_eq!(
            fingerprints,
            [
                public_of(&first).key.fingerprint(),
                public_of(&second).key.fingerprint()
            ]
        );
        let text = urd(&env, &root, &vars, &["key", "list", &url]).await;
        assert!(text.out.contains("desktop"), "{text:?}");
        // The new key signs in.
        let line = ["login", &url, "--key", second.to_str().unwrap(), "--json"];
        let signed = doc(&urd(&env, &root, &vars, &line).await);
        assert_eq!(signed["key"], public_of(&second).key.fingerprint());
        // A key of a type that does not sign in is refused before any call.
        let rsa = make_key(&keys, "rsa", &["-t", "rsa", "-b", "2048"], "");
        let rsa_pub = format!("{}.pub", rsa.display());
        let (code, details) = failed(
            &urd(
                &env,
                &root,
                &vars,
                &["key", "add", &url, &rsa_pub, "--json"],
            )
            .await,
        );
        assert_eq!(
            (code.as_str(), &details["problem"]),
            ("cannot-sign", &"unsupported-key".into())
        );
    });
}

#[test]
fn a_user_removes_a_lost_key_with_the_proof_of_another_and_sees_the_caps() {
    if !openssh() {
        return;
    }
    on_loopback(|env, root, server| async move {
        mkdir(&env, &root).await;
        let keys = root.join("keys");
        let laptop = make_key(&keys, "laptop", &["-t", "ed25519"], "");
        let desktop = make_key(&keys, "desktop", &["-t", "ed25519"], "");
        user_with(&server, "ada", &[&public_of(&laptop), &public_of(&desktop)]).await;
        // A key that a holder of the users right of mono added: it reaches mono, and
        // writes at most.
        let ci = make_key(&keys, "ci", &["-t", "ed25519"], "");
        users::add_key(
            &RealEnv::new(),
            &server.dir,
            "ada",
            &public_of(&ci).to_string(),
            ["mono".to_owned()].into(),
            Some(Op::Write),
            "lead",
        )
        .await
        .unwrap();
        let home = root.join("home");
        let vars = someone(&home, None);
        let url = server.url();
        let line = [
            "login",
            &url,
            "--user",
            "ada",
            "--key",
            desktop.to_str().unwrap(),
        ];
        assert_eq!(urd(&env, &root, &vars, &line).await.exit, Exit::Ok);
        // The list shows each key's cap.
        let listed = doc(&urd(&env, &root, &vars, &["key", "list", &url, "--json"]).await);
        let caps: Vec<&Value> = listed["keys"]
            .as_array()
            .unwrap()
            .iter()
            .map(|key| &key["max_op"])
            .collect();
        assert_eq!(caps, [&Value::Null, &Value::Null, &"write".into()]);
        let text = urd(&env, &root, &vars, &["key", "list", &url]).await;
        assert!(
            text.out
                .contains("ci (reaches mono, at most write, added by lead)"),
            "{text:?}"
        );

        // The laptop is lost: the key of the last sign-in proves its removal.
        let lost = public_of(&laptop).key.fingerprint();
        let line = ["key", "remove", &url, &lost, "--json"];
        let removed = doc(&urd(&env, &root, &vars, &line).await);
        assert_eq!(removed["schema"], "urd.key-remove.v1");
        assert_eq!(removed["user"], "ada");
        assert_eq!(removed["fingerprint"], lost.as_str());
        let listed = doc(&urd(&env, &root, &vars, &["key", "list", &url, "--json"]).await);
        assert_eq!(listed["keys"].as_array().unwrap().len(), 2);
        let line = ["login", &url, "--key", laptop.to_str().unwrap()];
        assert_ne!(urd(&env, &root, &vars, &line).await.exit, Exit::Ok);
        // The key that proves is never the key removed: refused before any call.
        let own = public_of(&desktop).key.fingerprint();
        let line = ["key", "remove", &url, &own, "--json"];
        let (code, details) = failed(&urd(&env, &root, &vars, &line).await);
        assert_eq!(
            (code.as_str(), &details["argument"]),
            ("usage", &"--key".into())
        );
        // Nor does a key of a narrower reach remove it: the server refuses.
        let ci_arg = ci.to_str().unwrap();
        let line = ["key", "remove", &url, &own, "--key", ci_arg, "--json"];
        let (code, _) = failed(&urd(&env, &root, &vars, &line).await);
        assert_eq!(code, "denied");
        // Another key of the same reach removes it: one added with the proof of the desktop.
        let tablet = make_key(&keys, "tablet", &["-t", "ed25519"], "");
        let tablet_arg = tablet.to_str().unwrap();
        let line = ["key", "add", &url, tablet_arg];
        assert_eq!(urd(&env, &root, &vars, &line).await.exit, Exit::Ok);
        let line = ["key", "remove", &url, &own, "--key", tablet_arg];
        let text = urd(&env, &root, &vars, &line).await;
        assert_eq!(text.exit, Exit::Ok, "{text:?}");
        assert!(text.out.contains(&own), "{text:?}");
        // The token of the desktop's sign-in is refused from the next call, saying why.
        let listing = ["key", "list", &url, "--json"];
        let refused = urd(&env, &root, &vars, &listing).await;
        let (code, _) = failed(&refused);
        assert_eq!(code, "unauthenticated");
        assert!(refused.out.contains(&own), "{refused:?}");
        let line = ["login", &url, "--key", tablet_arg];
        assert_eq!(urd(&env, &root, &vars, &line).await.exit, Exit::Ok);
        let listed = doc(&urd(&env, &root, &vars, &listing).await);
        let fingerprints: Vec<&str> = listed["keys"]
            .as_array()
            .unwrap()
            .iter()
            .map(|key| key["fingerprint"].as_str().unwrap())
            .collect();
        assert_eq!(
            fingerprints,
            [
                public_of(&ci).key.fingerprint(),
                public_of(&tablet).key.fingerprint()
            ]
        );
    });
}

#[test]
fn a_logout_or_a_token_given_by_hand_ends_the_renewals() {
    if !openssh() {
        return;
    }
    on_loopback(|env, root, server| async move {
        mkdir(&env, &root).await;
        let key = make_key(&root.join("keys"), "ada", &["-t", "ed25519"], "");
        user_with(&server, "ada", &[&public_of(&key)]).await;
        let home = root.join("home");
        let vars = someone(&home, None);
        let url = server.url();
        let login = [
            "login",
            &url,
            "--user",
            "ada",
            "--key",
            key.to_str().unwrap(),
        ];
        assert_eq!(urd(&env, &root, &vars, &login).await.exit, Exit::Ok);
        expire_soon(&home);
        let ran = urd(&env, &root, &vars, &["logout", &url, "--json"]).await;
        assert_eq!(doc(&ran)["forgotten"], true);
        // No sign-in by itself after a logout: the server wants a token again.
        let (code, _) = failed(&{
            let mut line = vec!["--json"];
            line.extend([
                "commit-files",
                "--url",
                &url,
                "--workspace",
                "signed",
                "-m",
                "one",
            ]);
            let file = root.join("one.txt");
            write(&env, &file, b"1\n").await;
            let put = format!("one.txt={}", file.display());
            line.extend(["--put", put.as_str()]);
            urd(&env, &root, &vars, &line).await
        });
        assert_eq!(code, "unauthenticated");
        let logins = std::fs::read_to_string(home.join("logins.toml")).unwrap_or_default();
        assert!(!logins.contains("127.0.0.1"), "{logins}");
        // A token given by hand is kept as it is, never replaced by a sign-in.
        assert_eq!(urd(&env, &root, &vars, &login).await.exit, Exit::Ok);
        expire_soon(&home);
        let by_hand = server.write.as_str().to_owned();
        let ran = super::common::urd_in(
            &env,
            &root,
            &vars,
            &["login", &url, "--token"],
            by_hand.as_bytes(),
        )
        .await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        assert_eq!(commits(&server, &root, &vars, 2).await.exit, Exit::Ok);
        assert!(
            kept_token(&home).contains(&by_hand),
            "the token given was replaced"
        );
    });
}

/// The time of `urd login` with a key file, from the call to the token kept, `ssh-keygen`
/// included: under 200 ms. Run by hand, built for release:
///
/// ```text
/// cargo test --release -p urd-cli --test it -- --ignored --nocapture remote::login::the_time
/// ```
///
/// It measures, and fails only if a sign-in fails.
#[test]
#[ignore = "a measure, run by hand in release"]
fn the_time_of_a_sign_in_with_a_key_file() {
    if !openssh() {
        return;
    }
    on_loopback(|env, root, server| async move {
        mkdir(&env, &root).await;
        let keys = root.join("keys");
        let ed25519 = make_key(&keys, "ed25519", &["-t", "ed25519"], "");
        let ecdsa = make_key(&keys, "ecdsa", &["-t", "ecdsa", "-b", "256"], "");
        user_with(&server, "ada", &[&public_of(&ed25519), &public_of(&ecdsa)]).await;
        let home = root.join("home");
        let vars = someone(&home, None);
        let url = server.url();
        for (name, key) in [("ssh-ed25519", &ed25519), ("ecdsa-sha2-nistp256", &ecdsa)] {
            let line = [
                "login",
                &url,
                "--user",
                "ada",
                "--key",
                key.to_str().unwrap(),
            ];
            let mut times = Vec::new();
            for n in 0..25 {
                let begun = std::time::Instant::now();
                let ran = urd(&env, &root, &vars, &line).await;
                let took = begun.elapsed();
                assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
                if n >= 5 {
                    times.push(took);
                }
            }
            times.sort_unstable();
            let median = times[times.len() / 2];
            println!(
                "urd login, a key file {name:<20} median {:>7.1} ms   slowest {:>7.1} ms   budget 200 ms: {}",
                median.as_secs_f64() * 1000.0,
                times[times.len() - 1].as_secs_f64() * 1000.0,
                if median <= std::time::Duration::from_millis(200) {
                    "within"
                } else {
                    "OVER"
                }
            );
        }
    });
}
