//! `urd help [COMMAND]...`: the help of the program or of a command, and with `--json`,
//! the tree of commands as data.
//!
//! Both come from the definition the parser reads (see [`crate::cli`]), so neither can
//! disagree with what the parser accepts.
//!
//! `urd help TOPIC` tells about what many commands share and no one command owns:
//! `revisions`, how a command names a changeset. With `--json`, the document
//! `urd.topic.v1`: the topic's name and its text.

use std::io;

use clap::ArgAction;
use serde::Serialize;
use urd_env::Env;

use crate::cli;
use crate::context::Context;
use crate::failure::{Details, Failure};
use crate::output::{Answer, Document};

/// The answer of `urd help`: the command asked about, with every command below it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Help {
    /// The command asked about: `urd` itself when none is named.
    pub command: CommandHelp,
    /// The help as text, for a person.
    #[serde(skip)]
    pub text: String,
}

/// A command, as `urd help --json` describes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CommandHelp {
    /// Its name: `urd` at the top.
    pub name: String,
    /// What it does, in one line.
    pub about: Option<String>,
    /// Its options and flags, in the order of its help. A global one, accepted after every
    /// command below this one too, is listed only where it is defined.
    pub options: Vec<OptionHelp>,
    /// Its arguments by position, in order.
    pub arguments: Vec<ArgumentHelp>,
    /// The commands below it.
    pub commands: Vec<CommandHelp>,
}

/// An option or a flag of a command.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct OptionHelp {
    /// Its long name, without `--`.
    pub long: Option<String>,
    /// Its short name, without `-`.
    pub short: Option<char>,
    /// The name of the value it takes; `None` for a flag, which takes none.
    pub value: Option<String>,
    /// Whether it must be given.
    pub required: bool,
    /// Whether it may be given more than once.
    pub repeats: bool,
    /// Whether every command below this one accepts it too.
    pub global: bool,
    /// What it does, in one line.
    pub help: Option<String>,
}

/// An argument of a command, by its position.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ArgumentHelp {
    /// The name of its value.
    pub name: String,
    /// Whether it must be given.
    pub required: bool,
    /// Whether it may be given more than once.
    pub repeats: bool,
    /// What it is, in one line.
    pub help: Option<String>,
}

impl Document for Help {
    const SCHEMA: &'static str = "urd.help.v1";
}

impl Answer for Help {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        out.write_all(self.text.as_bytes())
    }
}

/// Runs `urd help` for the command named by `path`, from the top: all of `urd` if it is
/// empty.
///
/// # Errors
///
/// `usage` if there is no such command.
#[allow(
    clippy::unused_async,
    reason = "every command has the same shape, whether it waits or not"
)]
pub async fn run<E: Env>(path: &[String], _context: &mut Context<E>) -> Result<Help, Failure> {
    let root = cli::command();
    let mut node = &root;
    for (depth, name) in path.iter().enumerate() {
        node = node
            .find_subcommand(name)
            .ok_or_else(|| unknown(&path[..depth], name))?;
    }
    let text = cli::help_text(path).ok_or_else(|| unknown(&[], &path.join(" ")))?;
    Ok(Help {
        command: describe(node),
        text,
    })
}

/// A topic of the help: what is not a command, but every command that reads it shares.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Topic {
    /// Its name: what `urd help` is given.
    pub name: String,
    /// What it says, for a person.
    pub text: String,
}

impl Document for Topic {
    const SCHEMA: &'static str = "urd.topic.v1";
}

impl Answer for Topic {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        out.write_all(self.text.as_bytes())
    }
}

/// The topics, by name, and what each says.
pub const TOPICS: [(&str, &str); 1] = [("revisions", crate::revision::TOPIC)];

/// Whether `path` names a topic rather than a command.
pub fn is_topic(path: &[String]) -> bool {
    matches!(path, [name] if TOPICS.iter().any(|(topic, _)| topic == name))
}

/// Runs `urd help TOPIC`: what the topic `path` names says.
///
/// # Errors
///
/// `usage` if `path` names no topic.
#[allow(
    clippy::unused_async,
    reason = "every command has the same shape, whether it waits or not"
)]
pub async fn topic<E: Env>(path: &[String], _context: &mut Context<E>) -> Result<Topic, Failure> {
    let name = path.join(" ");
    TOPICS
        .iter()
        .find(|(topic, _)| *topic == name)
        .map(|(topic, text)| Topic {
            name: (*topic).to_owned(),
            text: (*text).to_owned(),
        })
        .ok_or_else(|| unknown(&[], &name))
}

/// The failure of `urd help` for a command named `name` that is not below `parent`.
fn unknown(parent: &[String], name: &str) -> Failure {
    let full = std::iter::once("urd")
        .chain(parent.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(" ");
    Failure::new(
        format!("`{name}` is not a command of `{full}`"),
        Some(format!("`{}` lists them", cli::help_command(parent))),
        Details::Usage {
            problem: "unknown-command",
            argument: Some(name.to_owned()),
            value: None,
            suggestions: Vec::new(),
        },
    )
}

/// The description of `command` and of every command below it.
pub fn describe(command: &clap::Command) -> CommandHelp {
    CommandHelp {
        name: command.get_name().to_owned(),
        about: command.get_about().map(ToString::to_string),
        options: command
            .get_arguments()
            .filter(|arg| !arg.is_positional() && !arg.is_hide_set())
            .map(|arg| OptionHelp {
                long: arg.get_long().map(str::to_owned),
                short: arg.get_short(),
                value: arg.get_action().takes_values().then(|| value_name(arg)),
                required: arg.is_required_set(),
                repeats: repeats(arg),
                global: arg.is_global_set(),
                help: arg.get_help().map(ToString::to_string),
            })
            .collect(),
        arguments: command
            .get_positionals()
            .filter(|arg| !arg.is_hide_set())
            .map(|arg| ArgumentHelp {
                name: value_name(arg),
                required: arg.is_required_set(),
                repeats: repeats(arg),
                help: arg.get_help().map(ToString::to_string),
            })
            .collect(),
        commands: command
            .get_subcommands()
            .filter(|sub| !sub.is_hide_set())
            .map(describe)
            .collect(),
    }
}

/// The name of the value of `arg`: its first value name, or else its id in capitals, as
/// the help prints it.
pub fn value_name(arg: &clap::Arg) -> String {
    arg.get_value_names()
        .and_then(<[_]>::first)
        .map_or_else(|| arg.get_id().as_str().to_uppercase(), ToString::to_string)
}

/// Whether `arg` may be given more than once.
pub fn repeats(arg: &clap::Arg) -> bool {
    matches!(arg.get_action(), ArgAction::Append | ArgAction::Count)
        || arg
            .get_num_args()
            .is_some_and(|range| range.max_values() > 1)
}
