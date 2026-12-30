//! The programs of OpenSSH a sign-in runs: `ssh-add -L`, which lists the keys of the user's
//! agent, and `ssh-keygen`, which signs the bytes of a challenge with a key (`-Y sign`) and
//! tells a key with no passphrase (`-y -P ""`).
//!
//! Each runs as a child process, through the door to processes of `urd-node`
//! ([`urd_node::commands::run_with_vars`]): its program found in the folders of the path of
//! the call's variables, with arguments, never through a shell. It gets no variable but
//! those it needs, from the call's own, never the process's: the path and the home, the
//! agent's socket, and what asks for a passphrase or a touch (the display, `SSH_ASKPASS`,
//! the terminal). It reads nothing on its standard input; a passphrase it asks for is read
//! on the terminal, which it opens itself, or by `SSH_ASKPASS`. What it writes on its
//! standard error is kept to say why it failed: neither a key nor a token ever passes
//! through it.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::time::Duration;

use urd_auth::ssh::KeyLine;
use urd_env::{Fs, OpenOptions};
use urd_node::commands::{Ran, run_with_vars};

use crate::context::Vars;
use crate::failure::{Details, Failure};

/// The variables a program of OpenSSH is given, if the call has them.
const PASSED: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SSH_AUTH_SOCK",
    "SSH_ASKPASS",
    "SSH_ASKPASS_REQUIRE",
    "SSH_SK_PROVIDER",
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "XDG_RUNTIME_DIR",
    "TERM",
    "LANG",
    "LC_ALL",
    "SYSTEMROOT",
    "USERPROFILE",
    "PATHEXT",
];

/// How long a program may run when nobody waits at a terminal: a renewal, a list of keys.
pub(crate) const QUIET_LIMIT: Duration = Duration::from_secs(30);

/// How long a signature may take when its user may type a passphrase or touch a key.
pub(crate) const ASKING_LIMIT: Duration = Duration::from_secs(300);

/// The largest signature file read: an armored signature is far shorter.
const MAX_SIGNATURE_FILE: u64 = 64 << 10;

/// The failure of a sign-in that can't sign, for `problem`.
pub(crate) fn cannot_sign(message: String, hint: Option<String>, problem: &'static str) -> Failure {
    Failure::new(message, hint, Details::CannotSign { problem })
}

/// The file of the program `name` in the folders of the path of `vars`, on `fs`: the first
/// that opens, a link followed and a folder refused; `None` if there is none. A folder of
/// the path not given from the root is passed over.
pub(crate) fn program<F: Fs>(fs: &F, vars: &Vars, name: &str) -> Option<PathBuf> {
    let search = vars.get("PATH")?;
    let separator = if cfg!(windows) { ';' } else { ':' };
    let file = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_owned()
    };
    search
        .to_string_lossy()
        .split(separator)
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(&file))
        .find(|path| fs.open(path, &OpenOptions::read_only()).is_ok())
}

/// Runs `program` with `args`, the variables of `vars` it needs, for at most `limit`.
///
/// # Errors
///
/// `cannot-sign` if it can't be started.
fn run(program: &Path, args: &[&OsStr], vars: &Vars, limit: Duration) -> Result<Ran, Failure> {
    let args: Vec<OsString> = args.iter().map(|arg| (*arg).to_owned()).collect();
    let passed: Vec<(String, OsString)> = PASSED
        .iter()
        .filter_map(|name| Some(((*name).to_owned(), vars.get(name)?.to_owned())))
        .collect();
    run_with_vars(program, &args, &passed, limit).map_err(|error| {
        cannot_sign(
            format!("can't run {}: {error}", program.display()),
            None,
            "no-ssh-keygen",
        )
    })
}

/// `ssh-keygen`, on the path of `vars`.
///
/// # Errors
///
/// `cannot-sign` if there is none.
pub(crate) fn ssh_keygen<F: Fs>(fs: &F, vars: &Vars) -> Result<PathBuf, Failure> {
    program(fs, vars, "ssh-keygen").ok_or_else(|| {
        cannot_sign(
            "there is no ssh-keygen on the path: a sign-in signs with it".to_owned(),
            Some(
                "install OpenSSH, or keep a token with `urd login REMOTE --token`, the token on \
                 standard input"
                    .to_owned(),
            ),
            "no-ssh-keygen",
        )
    })
}

/// The keys of the user's agent, as `ssh-add -L` lists them: none if there is no agent,
/// no `ssh-add`, or it holds none. A line that is no key Urd reads is left out, and named
/// in the second list, by its type.
pub(crate) fn agent_keys<F: Fs>(fs: &F, vars: &Vars) -> (Vec<KeyLine>, Vec<String>) {
    if vars.get("SSH_AUTH_SOCK").is_none() {
        return (Vec::new(), Vec::new());
    }
    let Some(program) = program(fs, vars, "ssh-add") else {
        return (Vec::new(), Vec::new());
    };
    let Ok(ran) = run(&program, &[OsStr::new("-L")], vars, QUIET_LIMIT) else {
        return (Vec::new(), Vec::new());
    };
    if !ran.ok {
        return (Vec::new(), Vec::new());
    }
    let text = String::from_utf8_lossy(&ran.out);
    let (mut keys, mut others) = (Vec::new(), Vec::new());
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        match line.parse::<KeyLine>() {
            Ok(key) => keys.push(key),
            Err(_) => others.push(line.split(' ').next().unwrap_or_default().to_owned()),
        }
    }
    (keys, others)
}

/// Whether the private key `file` opens with no passphrase, as `ssh-keygen -y -P ""` tells,
/// with no question asked.
pub(crate) fn opens_alone<F: Fs>(fs: &F, vars: &Vars, file: &Path) -> bool {
    let Ok(keygen) = ssh_keygen(fs, vars) else {
        return false;
    };
    let args = [
        OsStr::new("-y"),
        OsStr::new("-P"),
        OsStr::new(""),
        OsStr::new("-f"),
        file.as_os_str(),
    ];
    run(&keygen, &args, vars, QUIET_LIMIT).is_ok_and(|ran| ran.ok)
}

/// The armored signature of the file `message`, in the namespace `namespace`, by the key
/// `key`: a private key, or a public key whose private half the agent holds. `ssh-keygen`
/// writes it beside the message, as `<message>.sig`, which is read and removed.
///
/// # Errors
///
/// `cannot-sign` if `ssh-keygen` is missing, fails, or writes no signature.
pub(crate) fn sign<F: Fs>(
    fs: &F,
    vars: &Vars,
    key: &Path,
    namespace: &str,
    message: &Path,
    limit: Duration,
) -> Result<String, Failure> {
    let keygen = ssh_keygen(fs, vars)?;
    let args = [
        OsStr::new("-Y"),
        OsStr::new("sign"),
        OsStr::new("-n"),
        OsStr::new(namespace),
        OsStr::new("-f"),
        key.as_os_str(),
        message.as_os_str(),
    ];
    let ran = run(&keygen, &args, vars, limit)?;
    let mut signature_file: OsString = message.as_os_str().to_owned();
    signature_file.push(".sig");
    let signature_file = PathBuf::from(signature_file);
    let read = crate::tokens::read_bounded(fs, &signature_file, MAX_SIGNATURE_FILE);
    let _ = fs.remove_file(&signature_file);
    match read {
        Ok(Some(bytes)) if ran.ok => String::from_utf8(bytes).map_err(|_| {
            cannot_sign(
                "ssh-keygen wrote a signature that is not text".to_owned(),
                None,
                "signing-failed",
            )
        }),
        _ => Err(cannot_sign(
            format!(
                "ssh-keygen could not sign with {}: {}",
                key.display(),
                ran.why()
            ),
            Some("check the key: its passphrase, or the agent that holds it".to_owned()),
            "signing-failed",
        )),
    }
}
