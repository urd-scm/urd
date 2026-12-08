//! The command line: its definition, which `clap` parses, and what a line that does not
//! parse becomes.
//!
//! The definition is the one source of truth: the parser reads it, the help is printed from
//! it, and `urd help --json` describes it, so the three can't disagree.

use std::ffi::OsString;
use std::path::PathBuf;

use clap::error::{ContextKind, ContextValue, ErrorKind};
use clap::{ArgAction, Args, CommandFactory, Parser, Subcommand};
use urd_types::path::RepoPath;

use crate::failure::{Details, Failure};

/// Version control for people and for programs.
#[derive(Debug, Parser)]
#[command(
    name = "urd",
    disable_help_flag = true,
    disable_version_flag = true,
    disable_help_subcommand = true
)]
pub struct Cli {
    /// Answer with one JSON document, for a program, instead of text
    #[arg(long, global = true)]
    pub json: bool,

    /// The top of the working copy, instead of searching up from the working directory
    #[arg(short = 'R', long, global = true, value_name = "DIR")]
    pub repository: Option<PathBuf>,

    /// Print help
    #[arg(short, long, global = true, action = ArgAction::Help)]
    help: Option<bool>,

    /// Print the version
    #[arg(long, global = true)]
    pub version: bool,

    /// The command to run
    #[command(subcommand)]
    pub command: Option<Command>,
}

/// The commands.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Make a repository, its working copy the current directory or DIR
    Init {
        /// The top of the working copy, made if missing
        #[arg(value_name = "DIR")]
        dir: Option<PathBuf>,
    },
    /// Show which files differ from the head, and what can't be tracked
    Status,
    /// Record every change of the working copy as a changeset, the new head
    Commit {
        /// The message: each -m is a paragraph
        #[arg(
            short = 'm',
            long = "message",
            value_name = "MESSAGE",
            required = true,
            action = ArgAction::Append
        )]
        messages: Vec<String>,
    },
    /// Show the history: changesets and their ancestors, each before its parents
    Log(LogArgs),
    /// Show a changeset, and what it changed against its first parent
    Show(ShowArgs),
    /// Show what differs between two changesets, or between one and the files on disk
    Diff(DiffArgs),
    /// Print the bytes of a file of a changeset
    Cat(CatArgs),
    /// List a directory of a changeset
    Ls(LsArgs),
    /// Print the version of urd
    Version,
    /// Print the help of urd or of a command; with --json, the commands as data
    Help {
        /// The command to tell about
        #[arg(value_name = "COMMAND")]
        command: Vec<String>,
    },
}

/// The arguments of `urd log`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Args)]
pub struct LogArgs {
    /// The changesets to start from, with their ancestors: @ if none is given
    #[arg(value_name = "REVISION")]
    pub revisions: Vec<String>,
    /// Leave out this changeset and its ancestors
    #[arg(long, value_name = "REVISION", action = ArgAction::Append)]
    pub exclude: Vec<String>,
    /// Give at most N changesets
    #[arg(long, value_name = "N", value_parser = limit)]
    pub limit: Option<usize>,
}

/// The arguments of `urd show`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Args)]
pub struct ShowArgs {
    /// The changeset to show: @ if none is given
    #[arg(value_name = "REVISION")]
    pub revision: Option<String>,
    /// Show the files after this path only, a path from the top
    #[arg(long, value_name = "PATH", value_parser = repo_path)]
    pub after: Option<RepoPath>,
    /// Show at most N files
    #[arg(long, value_name = "N", value_parser = limit)]
    pub limit: Option<usize>,
    /// Show N unchanged lines around each change, instead of 3
    #[arg(long, value_name = "N")]
    pub context: Option<u32>,
}

/// The arguments of `urd diff`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Args)]
pub struct DiffArgs {
    /// The old side: @ if not given
    #[arg(long, value_name = "REVISION")]
    pub from: Option<String>,
    /// The new side: the files on disk if not given
    #[arg(long, value_name = "REVISION")]
    pub to: Option<String>,
    /// Show the files after this path only, a path from the top
    #[arg(long, value_name = "PATH", value_parser = repo_path)]
    pub after: Option<RepoPath>,
    /// Show at most N files
    #[arg(long, value_name = "N", value_parser = limit)]
    pub limit: Option<usize>,
    /// Show N unchanged lines around each change, instead of 3
    #[arg(long, value_name = "N")]
    pub context: Option<u32>,
}

/// The arguments of `urd cat`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Args)]
pub struct CatArgs {
    /// The file: a revision, `:`, and its path from the top
    #[arg(value_name = "REVISION:PATH")]
    pub file: String,
}

/// The arguments of `urd ls`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Args)]
pub struct LsArgs {
    /// The directory: a revision (@ if none is given), then `:` and its path from the top
    #[arg(value_name = "REVISION[:PATH]")]
    pub dir: Option<String>,
    /// List every file below the directory, instead of its entries
    #[arg(short, long)]
    pub recursive: bool,
    /// List the entries after this path only, a path from the top
    #[arg(long, value_name = "PATH", value_parser = repo_path)]
    pub after: Option<RepoPath>,
    /// List at most N entries
    #[arg(long, value_name = "N", value_parser = limit)]
    pub limit: Option<usize>,
}

/// A limit: a number from 1.
fn limit(text: &str) -> Result<usize, String> {
    match text.parse::<usize>() {
        Ok(0) => Err("a limit is at least 1".to_owned()),
        Ok(n) => Ok(n),
        Err(error) => Err(error.to_string()),
    }
}

/// A path of the repository, from the top.
fn repo_path(text: &str) -> Result<RepoPath, String> {
    RepoPath::new(text).map_err(|error| format!("not a path of a repository: {error}"))
}

/// The definition of the command line, as the parser reads it.
pub fn command() -> clap::Command {
    Cli::command()
}

/// Parses the arguments of a call, without the program's name.
///
/// # Errors
///
/// What `clap` says of a line that does not parse; a request for help (`-h`, `--help`) is
/// an error of the kind [`ErrorKind::DisplayHelp`] too.
pub fn parse(args: &[OsString]) -> Result<Cli, clap::Error> {
    let line = std::iter::once(OsString::from("urd")).chain(args.iter().cloned());
    Cli::try_parse_from(line)
}

/// Whether the arguments ask for JSON: `--json` among those before any `--`. It holds
/// even when the line does not parse.
pub fn json_requested(args: &[OsString]) -> bool {
    args.iter()
        .take_while(|arg| *arg != "--")
        .any(|arg| arg == "--json")
}

/// The command that the arguments name, as the names from the top down, without `urd`:
/// what `urd help` should tell about when the line asks for help. It follows the
/// definition: subcommands are found by name, and the value of an option that takes one is
/// skipped. It stops at `--`.
pub fn command_path(args: &[OsString]) -> Vec<String> {
    let mut root = command();
    root.build();
    let mut node = &root;
    let mut path = Vec::new();
    let mut args = args.iter().map(OsString::as_os_str);
    while let Some(arg) = args.next() {
        let Some(arg) = arg.to_str() else { continue };
        if arg == "--" {
            break;
        }
        if let Some(long) = arg.strip_prefix("--") {
            if !long.contains('=') && takes_value(node, |a| a.get_long() == Some(long)) {
                args.next();
            }
        } else if let Some(shorts) = arg.strip_prefix('-').filter(|s| !s.is_empty()) {
            // A cluster of short flags; the first that takes a value takes the rest of the
            // argument, or the next one if nothing is left.
            for (at, short) in shorts.char_indices() {
                if takes_value(node, |a| a.get_short() == Some(short)) {
                    if at + short.len_utf8() == shorts.len() {
                        args.next();
                    }
                    break;
                }
            }
        } else if let Some(sub) = node.find_subcommand(arg) {
            path.push(sub.get_name().to_owned());
            node = sub;
        }
    }
    path
}

/// Whether the option of `node` that `is` picks takes a value.
fn takes_value(node: &clap::Command, is: impl Fn(&clap::Arg) -> bool) -> bool {
    node.get_arguments()
        .find(|arg| is(arg))
        .is_some_and(|arg| arg.get_action().takes_values())
}

/// The help of the command at `path`, as text, or `None` if there is no such command.
pub(crate) fn help_text(path: &[String]) -> Option<String> {
    let mut root = command();
    root.build();
    let mut node = &mut root;
    for name in path {
        node = node.find_subcommand_mut(name)?;
    }
    Some(node.render_help().to_string())
}

/// What `urd help` is for the command at `path`: `urd help`, `urd help version`.
pub(crate) fn help_command(path: &[String]) -> String {
    std::iter::once("urd help")
        .chain(path.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The failure of a line that does not parse, from what `clap` says of it, for the command
/// at `path`.
pub(crate) fn usage_failure(error: &clap::Error, path: &[String]) -> Failure {
    let rendered = error.render().to_string();
    let message = rendered
        .lines()
        .next()
        .unwrap_or_default()
        .trim_start_matches("error: ")
        .to_owned();
    let tips: Vec<&str> = rendered
        .lines()
        .filter_map(|line| line.trim().strip_prefix("tip: "))
        .collect();
    let hint = if tips.is_empty() {
        format!("`{}` tells what it accepts", help_command(path))
    } else {
        tips.join("\n")
    };
    let text = |kind| match error.get(kind) {
        Some(ContextValue::String(text)) => Some(text.clone()),
        Some(ContextValue::Strings(texts)) => texts.first().cloned(),
        _ => None,
    };
    let value = text(ContextKind::InvalidValue).filter(|value| !value.is_empty());
    let problem = match error.kind() {
        ErrorKind::InvalidSubcommand => "unknown-command",
        ErrorKind::UnknownArgument => "unknown-argument",
        ErrorKind::InvalidValue if value.is_none() => "missing-value",
        ErrorKind::InvalidValue | ErrorKind::ValueValidation | ErrorKind::NoEquals => {
            "invalid-value"
        }
        ErrorKind::MissingRequiredArgument => "missing-argument",
        ErrorKind::MissingSubcommand | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand => {
            "missing-command"
        }
        ErrorKind::TooManyValues | ErrorKind::TooFewValues | ErrorKind::WrongNumberOfValues => {
            "wrong-number-of-values"
        }
        ErrorKind::ArgumentConflict => "conflict",
        ErrorKind::InvalidUtf8 => "not-utf8",
        _ => "other",
    };
    let mut suggestions = Vec::new();
    for kind in [
        ContextKind::SuggestedSubcommand,
        ContextKind::SuggestedArg,
        ContextKind::SuggestedValue,
    ] {
        match error.get(kind) {
            Some(ContextValue::String(text)) => suggestions.push(text.clone()),
            Some(ContextValue::Strings(texts)) => suggestions.extend(texts.iter().cloned()),
            _ => {}
        }
    }
    Failure::new(
        message,
        Some(hint),
        Details::Usage {
            problem,
            argument: text(ContextKind::InvalidSubcommand)
                .or_else(|| text(ContextKind::InvalidArg)),
            value,
            suggestions,
        },
    )
}
