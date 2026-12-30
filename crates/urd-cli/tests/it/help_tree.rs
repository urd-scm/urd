//! The tree of `urd help --json` is whole: every command, option and argument of the
//! parser's definition is in it, as the definition says, and nothing else is.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use crate::support;

use serde_json::Value;
use urd_cli::Exit;
use urd_cli::commands::help::{repeats, value_name};

/// The entry of `list` whose `key` is `value`, which must be there once.
fn find<'a>(list: &'a Value, key: &str, value: &Value) -> &'a Value {
    let found: Vec<&Value> = list
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| &entry[key] == value)
        .collect();
    assert_eq!(found.len(), 1, "{key} = {value} in {list}");
    found[0]
}

fn text(value: Option<impl ToString>) -> Value {
    value.map_or(Value::Null, |value| Value::String(value.to_string()))
}

/// Checks that `node` describes `command` and everything below it.
fn check(command: &clap::Command, node: &Value) {
    assert_eq!(node["name"], command.get_name());
    assert_eq!(node["about"], text(command.get_about()));
    let args: Vec<&clap::Arg> = command
        .get_arguments()
        .filter(|arg| !arg.is_hide_set())
        .collect();
    let (positionals, options): (Vec<_>, Vec<_>) =
        args.into_iter().partition(|arg| arg.is_positional());
    assert_eq!(node["options"].as_array().unwrap().len(), options.len());
    for arg in options {
        let entry = match arg.get_long() {
            Some(long) => find(&node["options"], "long", &Value::from(long)),
            None => find(&node["options"], "short", &text(arg.get_short())),
        };
        assert_eq!(entry["short"], text(arg.get_short()), "{}", arg.get_id());
        let value = arg.get_action().takes_values().then(|| value_name(arg));
        assert_eq!(entry["value"], text(value), "{}", arg.get_id());
        assert_eq!(entry["required"], arg.is_required_set(), "{}", arg.get_id());
        assert_eq!(entry["repeats"], repeats(arg), "{}", arg.get_id());
        assert_eq!(entry["global"], arg.is_global_set(), "{}", arg.get_id());
        assert_eq!(entry["help"], text(arg.get_help()), "{}", arg.get_id());
    }
    let listed = node["arguments"].as_array().unwrap();
    assert_eq!(listed.len(), positionals.len());
    for (arg, entry) in positionals.into_iter().zip(listed) {
        assert_eq!(entry["name"], value_name(arg));
        assert_eq!(entry["required"], arg.is_required_set());
        assert_eq!(entry["repeats"], repeats(arg));
        assert_eq!(entry["help"], text(arg.get_help()));
    }
    let subcommands: Vec<&clap::Command> = command
        .get_subcommands()
        .filter(|sub| !sub.is_hide_set())
        .collect();
    assert_eq!(
        node["commands"].as_array().unwrap().len(),
        subcommands.len()
    );
    for sub in subcommands {
        check(
            sub,
            find(&node["commands"], "name", &Value::from(sub.get_name())),
        );
    }
}

#[test]
fn the_tree_has_every_command_and_option_of_the_parser() {
    let ran = support::run(&["help", "--json"]);
    assert_eq!(ran.exit, Exit::Ok);
    let document: Value = serde_json::from_str(&ran.out).unwrap();
    assert_eq!(document["schema"], "urd.help.v1");
    check(&urd_cli::cli::command(), &document["command"]);
}

#[test]
fn the_help_of_each_command_is_its_node() {
    let root = urd_cli::cli::command();
    for sub in root.get_subcommands() {
        let ran = support::run(&["help", sub.get_name(), "--json"]);
        let document: Value = serde_json::from_str(&ran.out).unwrap();
        check(sub, &document["command"]);
    }
}

#[test]
fn every_command_has_a_line_of_help() {
    fn walk(command: &clap::Command) {
        assert!(command.get_about().is_some(), "{}", command.get_name());
        for arg in command.get_arguments() {
            assert!(arg.get_help().is_some(), "{}", arg.get_id());
        }
        command.get_subcommands().for_each(walk);
    }
    walk(&urd_cli::cli::command());
}

#[test]
fn the_definition_is_consistent() {
    urd_cli::cli::command().debug_assert();
}
