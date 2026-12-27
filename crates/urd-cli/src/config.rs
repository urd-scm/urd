//! Configuration: two files in TOML, the user's and the repository's, and variables that
//! win over both.
//!
//! The keys:
//!
//! | Key | Type | What |
//! |---|---|---|
//! | `user.name` | string | who records changes: the name |
//! | `user.email` | string | who records changes: the email |
//! | `ignore.git` | boolean | whether a status follows git's ignore rules too (see [`crate::git`]): `.gitignore` files after `.urdignore` in each directory, git's own exclusions, then the user's global file. `urd init` sets it in the repository's file when the working copy is a git checkout; set or remove it by hand to change that |
//! | `checkout.links` | boolean | whether the system makes symbolic links in the working copy, `true` if absent. Where it makes none, as Windows for a user without the privilege to make them, a checkout writes each link as a file holding its target, and with `false` a status takes such a file for its link, a commit stores it as one (see [`urd_wc::Options::without_links`]). A clone, a sync or a switch that had to write links so sets it to `false`, unless the file says something of it already; never guessed otherwise. Read from the repository's file only |
//! | `remote.<name>.url` | string | the base URL of a repository on a server, under a name of the repository's (`urd remote add` writes it); read from the repository's file only |
//! | `server.remote` | string | the remote that is the repository's server: every command then works through it, and `.urd/store` keeps a cache of what it read (`urd publish` and `urd clone` write it); read from the repository's file only |
//! | `node.cache-limit` | integer or string | the most the caches of the daemon of the machine (`urd node`) take on the disk: bytes, or a number and a unit, `"10 GiB"` (see [`crate::node::parse_size`]); 10 GiB if absent. The variable `URD_NODE_CACHE_LIMIT` wins over it. Read from the user's file only |
//! | `merge.commands` | array of strings | the commands that the merges of a sync or a switch may run where the repository's attributes file declares them: a formatter (`format`), a command that makes a file again (`regenerate`). Each is a whole command on one line, its program by name then its arguments, between spaces or tabs, as the attributes file writes it: `["rustfmt --edition 2024", "cp src.txt gen.txt"]`. A command of the attributes file runs only if its program and every argument equal those of one of these, and as many: the same program with other arguments, or one more, does not run, and the sync or the switch names it (`refused`), for the user to allow it. Each program is found on the user's path when the command runs; one with a separator of paths never runs. None if absent (see [`crate::mounted::allowed`]). Read from the user's file only |
//!
//! A key that this version does not know is a warning, not a failure, as a newer version may
//! have written it. Nothing is ever guessed from the system: no login, no host name. A wrong
//! name in history is worse than a step of setup.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};

use toml::de::{DeTable, DeValue};
use urd_env::{Env, File, Fs, OpenOptions};
use urd_types::changeset::Person;

use crate::context::{System, Vars};
use crate::failure::{Details, Failure};

/// The name of a file of configuration, in the user's directory of configuration and in
/// the repository's directory.
pub const FILE_NAME: &str = "config.toml";

/// The largest file of configuration read: 1 MiB. A larger one is not valid.
pub const MAX_FILE_LEN: u64 = 1 << 20;

/// The variable that names the user's file, wherever it is.
pub const CONFIG_VAR: &str = "URD_CONFIG";
/// The variable whose value is the user's name, over both files.
pub const USER_NAME_VAR: &str = "URD_USER_NAME";
/// The variable whose value is the user's email, over both files.
pub const USER_EMAIL_VAR: &str = "URD_USER_EMAIL";

/// The key of the user's name.
pub const USER_NAME: &str = "user.name";
/// The key of the user's email.
pub const USER_EMAIL: &str = "user.email";

/// The key that says whether a status follows git's ignore rules.
pub const IGNORE_GIT: &str = "ignore.git";

/// The key that names the remote that is the repository's server.
pub const SERVER_REMOTE: &str = "server.remote";

/// The key that says whether the system makes links in the working copy.
pub const CHECKOUT_LINKS: &str = "checkout.links";

/// The key that bounds the caches of the daemon of the machine.
pub const NODE_CACHE_LIMIT: &str = "node.cache-limit";

/// The key that names the programs the merges may run.
pub const MERGE_COMMANDS: &str = "merge.commands";

/// The longest name of a remote, in bytes.
pub const MAX_REMOTE_NAME: usize = 64;

/// The user's file of configuration, or `None` if the variables name none.
///
/// It is the file named by `URD_CONFIG` if that is set (from `cwd` if it is relative).
/// Otherwise, on [`System::Unix`], `$XDG_CONFIG_HOME/urd/config.toml` if that variable is
/// an absolute path, else `$HOME/.config/urd/config.toml`; on [`System::Windows`],
/// `%APPDATA%\urd\config.toml`.
pub fn user_file(system: System, vars: &Vars, cwd: &Path) -> Option<PathBuf> {
    if let Some(file) = vars.get(CONFIG_VAR) {
        return Some(cwd.join(file));
    }
    let dir = match system {
        System::Unix => {
            // An absolute path, by the rule of Unix whatever system this runs on.
            let xdg = vars
                .get("XDG_CONFIG_HOME")
                .filter(|dir| dir.as_encoded_bytes().first() == Some(&b'/'));
            match xdg {
                Some(dir) => PathBuf::from(dir),
                None => Path::new(vars.get("HOME")?).join(".config"),
            }
        }
        System::Windows => PathBuf::from(vars.get("APPDATA")?),
    };
    Some(dir.join("urd").join(FILE_NAME))
}

/// What one file of configuration sets.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    /// `user.name`.
    pub user_name: Option<String>,
    /// `user.email`.
    pub user_email: Option<String>,
    /// `ignore.git`.
    pub ignore_git: Option<bool>,
    /// The remotes, `remote.<name>.url`: each name and its URL.
    pub remotes: BTreeMap<String, String>,
    /// `server.remote`.
    pub server: Option<String>,
    /// `checkout.links`.
    pub checkout_links: Option<bool>,
    /// `node.cache-limit`, in bytes.
    pub node_cache_limit: Option<u64>,
    /// `merge.commands`.
    pub merge_commands: Option<Vec<String>>,
}

/// Where the value of a setting came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    /// A variable of this name.
    Variable(&'static str),
    /// This file.
    File(PathBuf),
}

impl std::fmt::Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Variable(name) => write!(f, "the variable {name}"),
            Self::File(file) => write!(f, "{}", file.display()),
        }
    }
}

/// The value of a setting, and where it came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Setting<T = String> {
    /// The value.
    pub value: T,
    /// Where it came from.
    pub source: Source,
}

/// The configuration of a call: the variables, over the repository's file, over the
/// user's, key by key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// `user.name`.
    pub user_name: Option<Setting>,
    /// `user.email`.
    pub user_email: Option<Setting>,
    /// `ignore.git`.
    pub ignore_git: Option<Setting<bool>>,
    /// `checkout.links`, from the repository's file.
    pub checkout_links: Option<Setting<bool>>,
    /// `node.cache-limit`, in bytes, from the user's file.
    pub node_cache_limit: Option<Setting<u64>>,
    /// `merge.commands`, from the user's file.
    pub merge_commands: Option<Setting<Vec<String>>>,
    /// The user's file, read or not: where an identity belongs.
    pub user_file: Option<PathBuf>,
}

/// What a repository's own file says of its remotes: each name and its URL, and the one
/// that is its server, if one is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Remotes {
    /// The remotes, by name.
    pub remotes: BTreeMap<String, String>,
    /// The remote that is the repository's server.
    pub server: Option<String>,
}

/// Reads the configuration: the user's file `user` then the repository's `repository`, if
/// given and present, under the variables. Returns it and its warnings, one line each.
/// When the two are the same path, the file is read once, as the user's.
///
/// # Errors
///
/// `invalid-config` if a file is not valid; `io` if a file can't be read.
pub async fn load<E: Env>(
    env: &E,
    vars: &Vars,
    user: Option<&Path>,
    repository: Option<&Path>,
) -> Result<(Config, Vec<String>), Failure> {
    let mut config = Config {
        user_name: None,
        user_email: None,
        ignore_git: None,
        checkout_links: None,
        node_cache_limit: None,
        merge_commands: None,
        user_file: user.map(Path::to_path_buf),
    };
    let mut warnings = Vec::new();
    // One file named as both is read once: it would only say the same again, warnings
    // included. Paths are compared name by name, so the spelling of a name's separators
    // does not count.
    let repository = repository.filter(|file| Some(*file) != user);
    // Later wins: the user's file, the repository's, then the variables.
    for (file, own) in [(user, false), (repository, true)] {
        let Some(file) = file else {
            continue;
        };
        let Some(bytes) = read(env, file).await? else {
            continue;
        };
        let (settings, mut found) = parse(file, &bytes)?;
        warnings.append(&mut found);
        if !own && (!settings.remotes.is_empty() || settings.server.is_some()) {
            warnings.push(format!(
                "{}: remotes and a server belong in a repository's own file, `.urd/{FILE_NAME}`: \
                 ignored here",
                file.display()
            ));
        }
        if own && settings.node_cache_limit.is_some() {
            warnings.push(format!(
                "{}: `{NODE_CACHE_LIMIT}` belongs in the user's file: ignored here",
                file.display()
            ));
        }
        if own && settings.merge_commands.is_some() {
            warnings.push(format!(
                "{}: `{MERGE_COMMANDS}` belongs in the user's file: ignored here",
                file.display()
            ));
        }
        if !own && settings.checkout_links.is_some() {
            warnings.push(format!(
                "{}: `{CHECKOUT_LINKS}` belongs in a repository's own file, `.urd/{FILE_NAME}`: \
                 ignored here",
                file.display()
            ));
        }
        let from = |value| Setting {
            value,
            source: Source::File(file.to_path_buf()),
        };
        if let Some(value) = settings.user_name {
            config.user_name = Some(from(value));
        }
        if let Some(value) = settings.user_email {
            config.user_email = Some(from(value));
        }
        if let Some(value) = settings.ignore_git {
            config.ignore_git = Some(Setting {
                value,
                source: Source::File(file.to_path_buf()),
            });
        }
        if let Some(value) = settings.node_cache_limit.filter(|_| !own) {
            config.node_cache_limit = Some(Setting {
                value,
                source: Source::File(file.to_path_buf()),
            });
        }
        if let Some(value) = settings.merge_commands.filter(|_| !own) {
            config.merge_commands = Some(Setting {
                value,
                source: Source::File(file.to_path_buf()),
            });
        }
        if let Some(value) = settings.checkout_links.filter(|_| own) {
            config.checkout_links = Some(Setting {
                value,
                source: Source::File(file.to_path_buf()),
            });
        }
    }
    for (name, setting) in [
        (USER_NAME_VAR, &mut config.user_name),
        (USER_EMAIL_VAR, &mut config.user_email),
    ] {
        if let Some(value) = vars.get(name) {
            *setting = Some(Setting {
                value: value.to_string_lossy().into_owned(),
                source: Source::Variable(name),
            });
        }
    }
    Ok((config, warnings))
}

impl Config {
    /// Whether a status follows git's ignore rules: `ignore.git` is set, to `true`.
    pub fn follows_git_rules(&self) -> bool {
        self.ignore_git
            .as_ref()
            .is_some_and(|setting| setting.value)
    }

    /// Whether the system makes links in the working copy: unless `checkout.links` is set,
    /// to `false`.
    pub fn makes_links(&self) -> bool {
        self.checkout_links
            .as_ref()
            .is_none_or(|setting| setting.value)
    }

    /// Who the user is: the name and the email, each one line of text, not blank.
    ///
    /// # Errors
    ///
    /// `no-identity` if either is missing or not one line of text, with a hint that shows
    /// what to write, and where.
    pub fn identity(&self) -> Result<Person, Failure> {
        let mut missing = Vec::new();
        let mut problems = Vec::new();
        for (key, setting) in [(USER_NAME, &self.user_name), (USER_EMAIL, &self.user_email)] {
            match setting {
                None => {
                    missing.push(key);
                    problems.push(format!("{key} is not set"));
                }
                Some(setting) if !is_one_line(&setting.value) => {
                    missing.push(key);
                    problems.push(format!(
                        "{key} from {} is not one line of text",
                        setting.source
                    ));
                }
                Some(_) => {}
            }
        }
        match (&self.user_name, &self.user_email) {
            (Some(name), Some(email)) if missing.is_empty() => Ok(Person {
                name: name.value.clone(),
                email: email.value.clone(),
            }),
            _ => Err(no_identity(
                &problems.join("; "),
                missing,
                self.user_file.as_deref(),
            )),
        }
    }
}

/// Whether `value` is one line of text: not blank, no control character.
fn is_one_line(value: &str) -> bool {
    !value.trim().is_empty() && !value.chars().any(char::is_control)
}

fn no_identity(problems: &str, missing: Vec<&'static str>, file: Option<&Path>) -> Failure {
    let lines = format!("    {USER_NAME} = \"Your Name\"\n    {USER_EMAIL} = \"you@example.com\"");
    let hint = match file {
        Some(file) => format!(
            "write these two lines in {}, with your own name and email:\n{lines}",
            file.display()
        ),
        None => format!(
            "no file of configuration is known: name one with the variable {CONFIG_VAR}, and \
             write these two lines in it, with your own name and email:\n{lines}"
        ),
    };
    Failure::new(
        format!("no identity to record: {problems}"),
        Some(hint),
        Details::NoIdentity {
            missing,
            file: file.map(Path::to_path_buf),
        },
    )
}

/// The bytes of `file`, or `None` if it is missing.
///
/// # Errors
///
/// `invalid-config` if it is larger than [`MAX_FILE_LEN`]; `io` if it can't be read.
pub async fn read<E: Env>(env: &E, file: &Path) -> Result<Option<Vec<u8>>, Failure> {
    let fs = env.fs().clone();
    let path = file.to_path_buf();
    let read = env.blocking(move || read_capped(&fs, &path)).await;
    match read {
        Ok(Read::Missing) => Ok(None),
        Ok(Read::Bytes(bytes)) => Ok(Some(bytes)),
        Ok(Read::TooLarge) => Err(invalid_config(
            file,
            None,
            None,
            &format!("it is larger than {MAX_FILE_LEN} bytes"),
        )),
        Err(error) => Err(Failure::io("can't read", Some(file), &error)),
    }
}

/// What reading a file of configuration found.
pub(crate) enum Read {
    Missing,
    TooLarge,
    Bytes(Vec<u8>),
}

/// Reads `path` up to one byte past [`MAX_FILE_LEN`], so that a file that grows while it
/// is read is still caught.
pub(crate) fn read_capped<F: Fs>(fs: &F, path: &Path) -> io::Result<Read> {
    let file = match fs.open(path, &OpenOptions::read_only()) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Read::Missing),
        Err(error) => return Err(error),
    };
    if file.len()? > MAX_FILE_LEN {
        return Ok(Read::TooLarge);
    }
    let mut bytes = Vec::new();
    let mut chunk = [0; 8192];
    loop {
        match file.read_at(&mut chunk, bytes.len() as u64) {
            Ok(0) => return Ok(Read::Bytes(bytes)),
            Ok(n) => bytes.extend_from_slice(&chunk[..n]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
        if bytes.len() as u64 > MAX_FILE_LEN {
            return Ok(Read::TooLarge);
        }
    }
}

/// What the file `file`, whose content is `bytes`, sets, and the warnings of the keys it
/// sets that this version does not know.
///
/// # Errors
///
/// `invalid-config` if it is not UTF-8, not valid TOML, or gives a known key a value of
/// the wrong type.
pub fn parse(file: &Path, bytes: &[u8]) -> Result<(Settings, Vec<String>), Failure> {
    let text = std::str::from_utf8(bytes).map_err(|error| {
        let valid = &bytes[..error.valid_up_to()];
        let (line, column) = line_column(&String::from_utf8_lossy(valid), valid.len());
        invalid_config(file, Some((line, column)), None, "it is not UTF-8 text")
    })?;
    let table = DeTable::parse(text).map_err(|error| {
        let at = error.span().map(|span| line_column(text, span.start));
        invalid_config(file, at, None, error.message())
    })?;
    let mut settings = Settings::default();
    // The warnings, with where their key is, to give them in the order of the file.
    let mut unknown: Vec<(usize, String)> = Vec::new();
    for (key, value) in table.get_ref() {
        let name: &str = key.get_ref();
        if name == "ignore" {
            settings.ignore_git = parse_flag(file, text, value, ("ignore", "git"), &mut unknown)?;
            continue;
        }
        if name == "checkout" {
            let flag = ("checkout", "links");
            settings.checkout_links = parse_flag(file, text, value, flag, &mut unknown)?;
            continue;
        }
        if name == "remote" {
            parse_remotes(file, text, value, &mut settings, &mut unknown)?;
            continue;
        }
        if name == "server" {
            parse_server(file, text, value, &mut settings, &mut unknown)?;
            continue;
        }
        if name == "node" {
            settings.node_cache_limit = parse_node(file, text, value, &mut unknown)?;
            continue;
        }
        if name == "merge" {
            settings.merge_commands = parse_merge(file, text, value, &mut unknown)?;
            continue;
        }
        if name != "user" {
            unknown.push((key.span().start, name.to_owned()));
            continue;
        }
        let DeValue::Table(user) = value.get_ref() else {
            return Err(wrong_type(
                file,
                text,
                "user",
                "a table",
                value.span().start,
            ));
        };
        for (key, value) in user {
            let (slot, full) = match key.get_ref().as_ref() {
                "name" => (&mut settings.user_name, USER_NAME),
                "email" => (&mut settings.user_email, USER_EMAIL),
                other => {
                    unknown.push((key.span().start, format!("user.{other}")));
                    continue;
                }
            };
            let DeValue::String(string) = value.get_ref() else {
                return Err(wrong_type(file, text, full, "a string", value.span().start));
            };
            *slot = Some(string.to_string());
        }
    }
    unknown.sort();
    let warnings = unknown
        .into_iter()
        .map(|(at, key)| {
            let (line, column) = line_column(text, at);
            format!(
                "{}:{line}:{column}: unknown key `{key}`, ignored",
                file.display()
            )
        })
        .collect();
    Ok((settings, warnings))
}

/// The table `table` of the file `file`, whose text is `text`, whose one key is the flag
/// `key`: its value, if it sets it. Its other keys go to `unknown`, with where they are.
///
/// # Errors
///
/// `invalid-config` if it is not a table, or its flag not a boolean.
fn parse_flag(
    file: &Path,
    text: &str,
    value: &toml::Spanned<DeValue<'_>>,
    (table, key): (&str, &str),
    unknown: &mut Vec<(usize, String)>,
) -> Result<Option<bool>, Failure> {
    let DeValue::Table(fields) = value.get_ref() else {
        return Err(wrong_type(file, text, table, "a table", value.span().start));
    };
    let mut flag = None;
    for (name, value) in fields {
        if name.get_ref() != key {
            unknown.push((name.span().start, format!("{table}.{}", name.get_ref())));
            continue;
        }
        let DeValue::Boolean(set) = value.get_ref() else {
            return Err(wrong_type(
                file,
                text,
                &format!("{table}.{key}"),
                "true or false",
                value.span().start,
            ));
        };
        flag = Some(*set);
    }
    Ok(flag)
}

/// The table `node` of the file `file`, whose text is `text`: the bytes of its
/// `cache-limit`, if it sets it. Its other keys go to `unknown`, with where they are.
///
/// # Errors
///
/// `invalid-config` if it is not a table, or its limit neither a number of bytes nor a size
/// with a unit.
fn parse_node(
    file: &Path,
    text: &str,
    value: &toml::Spanned<DeValue<'_>>,
    unknown: &mut Vec<(usize, String)>,
) -> Result<Option<u64>, Failure> {
    let DeValue::Table(fields) = value.get_ref() else {
        return Err(wrong_type(
            file,
            text,
            "node",
            "a table",
            value.span().start,
        ));
    };
    let mut limit = None;
    for (name, value) in fields {
        if name.get_ref() != "cache-limit" {
            unknown.push((name.span().start, format!("node.{}", name.get_ref())));
            continue;
        }
        let bytes = match value.get_ref() {
            DeValue::Integer(integer) => {
                u64::from_str_radix(integer.as_str(), integer.radix()).ok()
            }
            DeValue::String(size) => crate::node::parse_size(size),
            _ => None,
        };
        let Some(bytes) = bytes else {
            return Err(wrong_type(
                file,
                text,
                NODE_CACHE_LIMIT,
                "a number of bytes, or a size such as \"10 GiB\"",
                value.span().start,
            ));
        };
        limit = Some(bytes);
    }
    Ok(limit)
}

/// The table `merge` of the file `file`, whose text is `text`: its `commands`, if it sets
/// them. Its other keys go to `unknown`, with where they are.
///
/// # Errors
///
/// `invalid-config` if it is not a table, its commands not an array of commands, each on
/// one line, its program a name without a separator of paths.
/// Whether `line` writes a command the user may allow: on one line, its program a name
/// without a separator of paths.
fn is_command(line: &str) -> bool {
    !line.contains('\n')
        && urd_text::Command::parse(line)
            .is_some_and(|command| urd_node::commands::is_name(&command.program))
}

fn parse_merge(
    file: &Path,
    text: &str,
    value: &toml::Spanned<DeValue<'_>>,
    unknown: &mut Vec<(usize, String)>,
) -> Result<Option<Vec<String>>, Failure> {
    let DeValue::Table(fields) = value.get_ref() else {
        return Err(wrong_type(
            file,
            text,
            "merge",
            "a table",
            value.span().start,
        ));
    };
    let names = "an array of commands, each on one line, its program named without a \
                 separator of paths, then its arguments";
    let mut commands = None;
    for (name, value) in fields {
        if name.get_ref() != "commands" {
            unknown.push((name.span().start, format!("merge.{}", name.get_ref())));
            continue;
        }
        let DeValue::Array(items) = value.get_ref() else {
            return Err(wrong_type(
                file,
                text,
                MERGE_COMMANDS,
                names,
                value.span().start,
            ));
        };
        let mut programs = Vec::with_capacity(items.len());
        for item in items {
            match item.get_ref() {
                DeValue::String(line) if is_command(line) => programs.push(line.to_string()),
                _ => {
                    return Err(wrong_type(
                        file,
                        text,
                        MERGE_COMMANDS,
                        names,
                        item.span().start,
                    ));
                }
            }
        }
        commands = Some(programs);
    }
    Ok(commands)
}

/// Whether the TOML `text` sets the key `name` at its top: a table or a value.
pub(crate) fn sets(text: &str, name: &str) -> bool {
    DeTable::parse(text)
        .is_ok_and(|table| table.get_ref().iter().any(|(key, _)| key.get_ref() == name))
}

/// The table `remote` of the file `file`, whose text is `text`, into `settings`: the URL of
/// each remote. Its other keys go to `unknown`, with where they are.
fn parse_remotes(
    file: &Path,
    text: &str,
    value: &toml::Spanned<DeValue<'_>>,
    settings: &mut Settings,
    unknown: &mut Vec<(usize, String)>,
) -> Result<(), Failure> {
    let DeValue::Table(remotes) = value.get_ref() else {
        return Err(wrong_type(
            file,
            text,
            "remote",
            "a table",
            value.span().start,
        ));
    };
    for (remote, value) in remotes {
        let remote: &str = remote.get_ref();
        let DeValue::Table(fields) = value.get_ref() else {
            return Err(wrong_type(
                file,
                text,
                &format!("remote.{remote}"),
                "a table",
                value.span().start,
            ));
        };
        for (key, value) in fields {
            if key.get_ref() != "url" {
                unknown.push((
                    key.span().start,
                    format!("remote.{remote}.{}", key.get_ref()),
                ));
                continue;
            }
            let DeValue::String(url) = value.get_ref() else {
                return Err(wrong_type(
                    file,
                    text,
                    &format!("remote.{remote}.url"),
                    "a string",
                    value.span().start,
                ));
            };
            settings.remotes.insert(remote.to_owned(), url.to_string());
        }
    }
    Ok(())
}

/// The table `server` of the file `file`, whose text is `text`, into `settings`. Its other
/// keys go to `unknown`, with where they are.
fn parse_server(
    file: &Path,
    text: &str,
    value: &toml::Spanned<DeValue<'_>>,
    settings: &mut Settings,
    unknown: &mut Vec<(usize, String)>,
) -> Result<(), Failure> {
    let DeValue::Table(server) = value.get_ref() else {
        return Err(wrong_type(
            file,
            text,
            "server",
            "a table",
            value.span().start,
        ));
    };
    for (key, value) in server {
        if key.get_ref() != "remote" {
            unknown.push((key.span().start, format!("server.{}", key.get_ref())));
            continue;
        }
        let DeValue::String(remote) = value.get_ref() else {
            return Err(wrong_type(
                file,
                text,
                SERVER_REMOTE,
                "a string",
                value.span().start,
            ));
        };
        settings.server = Some(remote.to_string());
    }
    Ok(())
}

fn wrong_type(file: &Path, text: &str, key: &str, kind: &str, at: usize) -> Failure {
    invalid_config(
        file,
        Some(line_column(text, at)),
        Some(key.to_owned()),
        &format!("`{key}` must be {kind}"),
    )
}

/// The failure of the file of configuration `file`, at the line and column `at` if one place
/// is at fault, of the value of `key` if one is: `why`.
pub(crate) fn invalid_config(
    file: &Path,
    at: Option<(usize, usize)>,
    key: Option<String>,
    why: &str,
) -> Failure {
    let place = match at {
        Some((line, column)) => format!("{}:{line}:{column}", file.display()),
        None => file.display().to_string(),
    };
    Failure::new(
        format!("invalid configuration in {place}: {why}"),
        None,
        Details::InvalidConfig {
            file: file.to_path_buf(),
            line: at.map(|(line, _)| line),
            column: at.map(|(_, column)| column),
            key,
        },
    )
}

/// The line and the column, both from 1, of the byte `offset` of `text`; the column counts
/// characters.
pub(crate) fn line_column(text: &str, offset: usize) -> (usize, usize) {
    let mut offset = offset.min(text.len());
    while !text.is_char_boundary(offset) {
        offset -= 1;
    }
    let before = &text[..offset];
    let line = before.matches('\n').count() + 1;
    let start = before.rfind('\n').map_or(0, |at| at + 1);
    (line, before[start..].chars().count() + 1)
}

/// What the repository's own file `file` says of its remotes; nothing if it is missing.
///
/// # Errors
///
/// `invalid-config` if the file is not valid, or if `server.remote` names a remote that it
/// does not give; `io` if it can't be read.
pub async fn remotes<E: Env>(env: &E, file: &Path) -> Result<Remotes, Failure> {
    let Some(bytes) = read(env, file).await? else {
        return Ok(Remotes::default());
    };
    let (settings, _) = parse(file, &bytes)?;
    if let Some(server) = &settings.server
        && !settings.remotes.contains_key(server)
    {
        return Err(invalid_config(
            file,
            None,
            Some(SERVER_REMOTE.to_owned()),
            &format!("`{SERVER_REMOTE}` names `{server}`, a remote that the file does not give"),
        ));
    }
    Ok(Remotes {
        remotes: settings.remotes,
        server: settings.server,
    })
}

/// Whether `name` can be a remote's: 1 to [`MAX_REMOTE_NAME`] ASCII letters, digits, `-`
/// and `_`, so that it is a key of TOML as it is.
pub fn is_remote_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_REMOTE_NAME
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

/// Writes `remotes` in the repository's own file `file`, in the directory `dir`, in place of
/// what it said of them: the tables `remote` and `server` are taken out of its text, line by
/// line, and written again at its end. The rest of the file stays as it was, comments
/// included. Durable when it returns.
///
/// # Errors
///
/// `invalid-config` if the file is not valid, or says something of its remotes in a form
/// that can't be taken out line by line (a dotted key outside their tables): then it is
/// left as it was, for a person to edit; `io` if it can't be read or written.
pub fn write_remotes<F: Fs>(
    fs: &F,
    dir: &Path,
    file: &Path,
    remotes: &Remotes,
) -> Result<(), Failure> {
    let text = match read_capped(fs, file)
        .map_err(|error| Failure::io("can't read", Some(file), &error))?
    {
        Read::Missing => String::new(),
        Read::TooLarge => {
            return Err(invalid_config(
                file,
                None,
                None,
                &format!("it is larger than {MAX_FILE_LEN} bytes"),
            ));
        }
        Read::Bytes(bytes) => {
            parse(file, &bytes)?;
            // Valid UTF-8: it parsed.
            String::from_utf8_lossy(&bytes).into_owned()
        }
    };
    let mut kept = String::new();
    let mut skipping = false;
    for line in text.split_inclusive('\n') {
        if let Some(table) = table_header(line) {
            skipping = table == "server" || table == "remote" || table.starts_with("remote.");
        }
        if !skipping {
            kept.push_str(line);
        }
    }
    let mut out = kept.trim_end().to_owned();
    for (name, url) in &remotes.remotes {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        let _ = write!(out, "[remote.{name}]\nurl = {}", toml_string(url));
    }
    if let Some(server) = &remotes.server {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        let _ = write!(out, "[server]\nremote = {}", toml_string(server));
    }
    if !out.is_empty() {
        out.push('\n');
    }
    let (settings, _) = parse(file, out.as_bytes())?;
    if settings.remotes != remotes.remotes || settings.server != remotes.server {
        return Err(invalid_config(
            file,
            None,
            None,
            "it gives remotes in a form urd can't rewrite: edit it by hand, with a table \
             `[remote.NAME]` for each and `[server]` for the server",
        ));
    }
    write_durably(fs, dir, file, out.as_bytes())
}

/// What a repository's own file said of a flag, as [`record_flag`] found it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Recorded {
    /// It said nothing of it: it says the value given now, durably.
    Now,
    /// It says this already: it was left as it was.
    Said(bool),
    /// It has the flag's table without the flag: it was left as it was, for a person to
    /// edit, as a table can't be written twice.
    TableWithout,
}

/// Sets the flag `table.key` to `value` in the repository's own file `file`, in the
/// directory `dir`, unless the file says something of it already, as `said` reads it from
/// what the file sets: written at its end as a table of its own, the rest of the file as it
/// was; or, where the file is missing or blank, as the whole file after the line
/// `comment`. Durable when it returns.
///
/// # Errors
///
/// `invalid-config` if the file is not valid; `io` if it can't be read or written.
pub(crate) fn record_flag<F: Fs>(
    fs: &F,
    dir: &Path,
    file: &Path,
    (table, key, value): (&str, &str, bool),
    said: fn(&Settings) -> Option<bool>,
    comment: &str,
) -> Result<Recorded, Failure> {
    let flag = format!("[{table}]\n{key} = {value}\n");
    let read =
        read_capped(fs, file).map_err(|error| Failure::io("can't read", Some(file), &error))?;
    let text = match read {
        Read::Missing => format!("{comment}\n{flag}"),
        Read::TooLarge => {
            return Err(invalid_config(
                file,
                None,
                None,
                &format!("it is larger than {MAX_FILE_LEN} bytes"),
            ));
        }
        Read::Bytes(bytes) => {
            let (settings, _) = parse(file, &bytes)?;
            if let Some(set) = said(&settings) {
                return Ok(Recorded::Said(set));
            }
            // Valid UTF-8: it parsed.
            let text = String::from_utf8_lossy(&bytes).into_owned();
            if sets(&text, table) {
                return Ok(Recorded::TableWithout);
            }
            if text.trim().is_empty() {
                format!("{comment}\n{flag}")
            } else {
                let end = if text.ends_with('\n') { "" } else { "\n" };
                format!("{text}{end}\n{flag}")
            }
        }
    };
    write_durably(fs, dir, file, text.as_bytes())?;
    Ok(Recorded::Now)
}

/// The name of the table a line of TOML opens, if it opens one: `[a.b]` and `[[a.b]]` are
/// `a.b`, spaces taken out.
fn table_header(line: &str) -> Option<String> {
    let line = line.trim();
    let inner = line.strip_prefix('[')?;
    let inner = inner.strip_prefix('[').unwrap_or(inner);
    let end = inner.find(']')?;
    Some(
        inner[..end]
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect(),
    )
}

/// `value` as a basic string of TOML, quoted, with what must be escaped escaped.
pub(crate) fn toml_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04X}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Writes `bytes` as the file `path` in the directory `dir`: a new file beside it, synced,
/// renamed over it, and the directory synced.
///
/// # Errors
///
/// `io` if the disk fails.
pub(crate) fn write_durably<F: Fs>(
    fs: &F,
    dir: &Path,
    path: &Path,
    bytes: &[u8],
) -> Result<(), Failure> {
    let name = path.file_name().map_or_else(
        || FILE_NAME.into(),
        |name| name.to_string_lossy().into_owned(),
    );
    let new = dir.join(format!("{name}.new"));
    let options = OpenOptions {
        truncate: true,
        ..OpenOptions::create()
    };
    fs.open(&new, &options)
        .and_then(|file| {
            file.write_all_at(bytes, 0)?;
            file.sync_data()
        })
        .and_then(|()| fs.rename(&new, path))
        .and_then(|()| fs.sync_dir(dir))
        .map_err(|error| Failure::io("can't write", Some(path), &error))
}
