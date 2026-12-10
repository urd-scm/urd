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
//!
//! A key that this version does not know is a warning, not a failure, as a newer version may
//! have written it. Nothing is ever guessed from the system: no login, no host name. A wrong
//! name in history is worse than a step of setup.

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
    /// The user's file, read or not: where an identity belongs.
    pub user_file: Option<PathBuf>,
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
        user_file: user.map(Path::to_path_buf),
    };
    let mut warnings = Vec::new();
    // One file named as both is read once: it would only say the same again, warnings
    // included. Paths are compared name by name, so the spelling of a name's separators
    // does not count.
    let repository = repository.filter(|file| Some(*file) != user);
    // Later wins: the user's file, the repository's, then the variables.
    for file in [user, repository].into_iter().flatten() {
        let Some(bytes) = read(env, file).await? else {
            continue;
        };
        let (settings, mut found) = parse(file, &bytes)?;
        warnings.append(&mut found);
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
            let DeValue::Table(ignore) = value.get_ref() else {
                return Err(wrong_type(
                    file,
                    text,
                    "ignore",
                    "a table",
                    value.span().start,
                ));
            };
            for (key, value) in ignore {
                if key.get_ref() != "git" {
                    unknown.push((key.span().start, format!("ignore.{}", key.get_ref())));
                    continue;
                }
                let DeValue::Boolean(follows) = value.get_ref() else {
                    return Err(wrong_type(
                        file,
                        text,
                        IGNORE_GIT,
                        "true or false",
                        value.span().start,
                    ));
                };
                settings.ignore_git = Some(*follows);
            }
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

/// Whether the TOML `text` sets the key `name` at its top: a table or a value.
pub(crate) fn sets(text: &str, name: &str) -> bool {
    DeTable::parse(text)
        .is_ok_and(|table| table.get_ref().iter().any(|(key, _)| key.get_ref() == name))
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
