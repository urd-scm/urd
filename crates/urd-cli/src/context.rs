//! What a command may use of its call: the environment, the working directory, the
//! variables, and the repository and the configuration, looked up when it first asks.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use urd_env::Env;
use urd_types::changeset::Person;

use crate::config::{self, Config};
use crate::failure::{Code, Failure};
use crate::git::IgnoreRules;
use crate::mounted::{self, Mounted};
use crate::repository::{self, Location, Origin};

/// The variable that names the top of the working copy, as `-R` does.
pub const REPOSITORY_VAR: &str = "URD_REPOSITORY";

/// A family of systems, for the rules that differ between them: where the user's
/// configuration is, and whether the names of variables have a case.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum System {
    /// Linux, macOS and the other systems of the Unix family.
    Unix,
    /// Windows.
    Windows,
}

impl System {
    /// The system this program was built for.
    pub const CURRENT: Self = if cfg!(windows) {
        Self::Windows
    } else {
        Self::Unix
    };
}

/// The environment variables of a call, as the system gave them.
///
/// A variable set to the empty string counts as not set, so that `URD_CONFIG=` turns a
/// setting off rather than naming a file without a name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Vars {
    map: BTreeMap<String, OsString>,
    system: System,
}

impl Vars {
    /// The variables in `map`, on `system`: on Windows, names compare without regard to
    /// case, as the system compares them.
    pub fn new(map: BTreeMap<String, OsString>, system: System) -> Self {
        Self { map, system }
    }

    /// The system the variables are of.
    pub fn system(&self) -> System {
        self.system
    }

    /// The value of the variable `name`; `None` if it is not set, or set to the empty
    /// string.
    pub fn get(&self, name: &str) -> Option<&OsStr> {
        let value = self.map.get(name).or_else(|| {
            (self.system == System::Windows)
                .then(|| {
                    self.map
                        .iter()
                        .find(|(key, _)| key.eq_ignore_ascii_case(name))
                        .map(|(_, value)| value)
                })
                .flatten()
        })?;
        (!value.is_empty()).then_some(value.as_os_str())
    }
}

/// What a command may use of its call, beyond its arguments.
///
/// The repository and the configuration are looked up the first time a command asks for
/// them, and kept: a command that needs neither touches no file.
#[derive(Debug)]
pub struct Context<E: Env> {
    env: E,
    cwd: PathBuf,
    vars: Vars,
    /// The directory `-R` named, as given.
    repository_option: Option<PathBuf>,
    warnings: Vec<String>,
    location: Option<Location>,
    /// Whether the repository found is a virtual working copy, once looked at.
    mounted: Looked,
    config: Option<Config>,
    /// Tells the offset of the local time zone, in minutes, if it can.
    utc_offset: fn() -> Option<i16>,
    /// Whether standard output and standard error are terminals.
    terminals: (bool, bool),
    /// Standard input.
    stdin: Stdin,
}

/// Standard input, as the program gives it: a function that opens it, called by a command
/// that reads it. The library reads no other input of the process.
#[derive(Clone)]
pub struct Stdin(Arc<dyn Fn() -> Box<dyn io::Read + Send> + Send + Sync>);

impl Stdin {
    /// The input `open` opens, each time it is asked for.
    pub fn new(open: impl Fn() -> Box<dyn io::Read + Send> + Send + Sync + 'static) -> Self {
        Self(Arc::new(open))
    }

    /// An input that holds nothing.
    pub fn empty() -> Self {
        Self::new(|| Box::new(io::empty()))
    }

    /// An input that holds `bytes`.
    pub fn bytes(bytes: Vec<u8>) -> Self {
        Self::new(move || Box::new(io::Cursor::new(bytes.clone())))
    }

    /// Opens it.
    pub fn open(&self) -> Box<dyn io::Read + Send> {
        (self.0)()
    }
}

impl fmt::Debug for Stdin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Stdin(…)")
    }
}

/// What the repository found was seen to be.
#[derive(Clone, Debug)]
enum Looked {
    /// Not looked at yet.
    Not,
    /// A materialized working copy.
    Materialized,
    /// A virtual working copy.
    Mounted(Mounted),
}

impl<E: Env> Context<E> {
    /// The context of a call in the working directory `cwd`, with the variables `vars`.
    pub fn new(env: E, cwd: PathBuf, vars: Vars) -> Self {
        Self {
            env,
            cwd,
            vars,
            repository_option: None,
            warnings: Vec::new(),
            location: None,
            mounted: Looked::Not,
            config: None,
            utc_offset: || None,
            terminals: (false, false),
            stdin: Stdin::empty(),
        }
    }

    /// The same, with standard input `stdin`. Without it, standard input holds nothing.
    #[must_use]
    pub fn with_stdin(mut self, stdin: Stdin) -> Self {
        self.stdin = stdin;
        self
    }

    /// Standard input, opened.
    pub fn input(&self) -> Box<dyn io::Read + Send> {
        self.stdin.open()
    }

    /// The same, with standard output a terminal if `stdout`, and standard error if
    /// `stderr`. Without it, neither is.
    #[must_use]
    pub fn with_terminals(mut self, stdout: bool, stderr: bool) -> Self {
        self.terminals = (stdout, stderr);
        self
    }

    /// Whether standard output is a terminal.
    pub fn stdout_is_terminal(&self) -> bool {
        self.terminals.0
    }

    /// Whether standard error is a terminal.
    pub fn stderr_is_terminal(&self) -> bool {
        self.terminals.1
    }

    /// The same, with the directory that `-R` named.
    #[must_use]
    pub fn with_repository_option(mut self, dir: Option<PathBuf>) -> Self {
        self.repository_option = dir;
        self
    }

    /// The same, with `tell`, which tells the offset of the local time zone from UTC, in
    /// minutes, if it can. Without it, the zone is unknown.
    #[must_use]
    pub fn with_utc_offset(mut self, tell: fn() -> Option<i16>) -> Self {
        self.utc_offset = tell;
        self
    }

    /// The offset of the local time zone from UTC now, in minutes, east positive; `None` if
    /// it can't be told. Looked up at each call: only a command that records a time asks.
    pub fn utc_offset(&self) -> Option<i16> {
        (self.utc_offset)()
    }

    /// The environment: the disk, and everything else of the outside world.
    pub fn env(&self) -> &E {
        &self.env
    }

    /// The working directory of the call.
    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    /// The variables of the call.
    pub fn vars(&self) -> &Vars {
        &self.vars
    }

    /// The directory that `-R` named, as given.
    pub fn repository_option(&self) -> Option<&Path> {
        self.repository_option.as_deref()
    }

    /// Adds a warning, unless the same one was given already: printed on standard error,
    /// one line each, once the command is done.
    pub fn warn(&mut self, warning: String) {
        if !self.warnings.contains(&warning) {
            self.warnings.push(warning);
        }
    }

    /// The warnings given so far.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Where the repository is: at the directory `-R` names, else at the one the variable
    /// `URD_REPOSITORY` names, else the first found up from the working directory. A
    /// relative directory is taken from the working directory.
    ///
    /// # Errors
    ///
    /// `not-a-repository` if there is none there; `virtual-working-copy` if it is a virtual
    /// working copy, `not-mounted` if one that is not mounted; `io` if the disk fails.
    pub async fn repository(&mut self) -> Result<Location, Failure> {
        let location = self.located().await?;
        if self.mounted().await?.is_some() {
            return Err(mounted::refused(&location.top));
        }
        Ok(location)
    }

    /// The virtual working copy the call is in, if it is in one: where the repository is
    /// found ([`repository`](Self::repository)) is one the machine's daemon mounts.
    ///
    /// # Errors
    ///
    /// `not-a-repository` if there is no repository there; `not-mounted` if it is a virtual
    /// working copy that is not mounted (see [`mounted::of`]); `io` if the disk fails.
    pub async fn mounted(&mut self) -> Result<Option<Mounted>, Failure> {
        match &self.mounted {
            Looked::Materialized => return Ok(None),
            Looked::Mounted(mounted) => return Ok(Some(mounted.clone())),
            Looked::Not => {}
        }
        let location = self.located().await?;
        let node = crate::node::folder(&self.vars);
        // Boxed: every command that needs the repository waits for it, and the daemon's
        // calls it may make are large.
        let mounted = Box::pin(mounted::of(&self.env, node.as_deref(), &location)).await?;
        self.mounted = match &mounted {
            Some(mounted) => Looked::Mounted(mounted.clone()),
            None => Looked::Materialized,
        };
        Ok(mounted)
    }

    /// Where the repository is, virtual or not, mounted or not.
    ///
    /// # Errors
    ///
    /// `not-a-repository` if there is none there; `io` if the disk fails.
    pub(crate) async fn located(&mut self) -> Result<Location, Failure> {
        if let Some(location) = &self.location {
            return Ok(location.clone());
        }
        let location = match self.search().await {
            // A daemon that just started may not have mounted its working copies again yet:
            // once it has, the search is made again.
            Err(failure)
                if failure.code == Code::NotARepository
                    && Box::pin(mounted::remounted(
                        &self.env,
                        crate::node::folder(&self.vars).as_deref(),
                        &self.search_start(),
                    ))
                    .await =>
            {
                self.search().await?
            }
            found => found?,
        };
        self.location = Some(location.clone());
        Ok(location)
    }

    /// Where the repository is, as [`located`](Self::located) looks for it once.
    async fn search(&self) -> Result<Location, Failure> {
        if let Some(dir) = &self.repository_option {
            repository::at(&self.env, &self.cwd.join(dir), Origin::Option).await
        } else if let Some(dir) = self.vars.get(REPOSITORY_VAR) {
            repository::at(&self.env, &self.cwd.join(dir), Origin::Variable).await
        } else {
            repository::find(&self.env, &self.cwd).await
        }
    }

    /// Where the search for the repository starts: the directory `-R` or the variable
    /// names, else the working directory.
    fn search_start(&self) -> PathBuf {
        match (&self.repository_option, self.vars.get(REPOSITORY_VAR)) {
            (Some(dir), _) => self.cwd.join(dir),
            (None, Some(dir)) => self.cwd.join(dir),
            (None, None) => self.cwd.clone(),
        }
    }

    /// The configuration: the user's file, then the repository's if the call is in one,
    /// under the variables. Keys this version does not know are warnings.
    ///
    /// # Errors
    ///
    /// `invalid-config` if a file is not valid; `io` if the disk fails.
    pub async fn config(&mut self) -> Result<&Config, Failure> {
        if let Some(config) = self.config.take() {
            return Ok(self.config.insert(config));
        }
        let user = config::user_file(self.vars.system(), &self.vars, &self.cwd);
        // Outside a repository, there is only the user's file; and in a virtual working copy,
        // whose `.urd` holds none, which leaves the commands that need none to work there
        // while it is not mounted.
        let repository = match self.repository().await {
            Ok(location) => Some(location.dir.join(config::FILE_NAME)),
            Err(failure)
                if matches!(
                    failure.code,
                    Code::NotARepository | Code::VirtualWorkingCopy | Code::NotMounted
                ) =>
            {
                None
            }
            Err(failure) => return Err(failure),
        };
        let (config, warnings) = config::load(
            &self.env,
            &self.vars,
            user.as_deref(),
            repository.as_deref(),
        )
        .await?;
        for warning in warnings {
            self.warn(warning);
        }
        Ok(self.config.insert(config))
    }

    /// Who the user is, for a command that records it.
    ///
    /// # Errors
    ///
    /// `no-identity` if the name or the email is missing or not one line of text; the
    /// errors of [`Context::config`].
    pub async fn identity(&mut self) -> Result<Person, Failure> {
        self.config().await?.identity()
    }

    /// The ignore rules a status follows, as the configuration says: git's too where
    /// `ignore.git` is true, its files found through the variables of the call; without
    /// links where `checkout.links` is false.
    ///
    /// # Errors
    ///
    /// The errors of [`Context::config`].
    pub async fn ignore_rules(&mut self) -> Result<IgnoreRules, Failure> {
        let config = self.config().await?;
        let (follows, links) = (config.follows_git_rules(), config.makes_links());
        let rules = if follows {
            IgnoreRules::git(self.vars.clone())
        } else {
            IgnoreRules::urd()
        };
        Ok(if links { rules } else { rules.without_links() })
    }
}
