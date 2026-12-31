//! The agent that does a command's work for its user, as the command line or the
//! environment names it: `--provenance MODEL` (`URD_PROVENANCE`), `--agent-id ID`
//! (`URD_AGENT_ID`) and `--agent-program PROGRAM` (`URD_AGENT_PROGRAM`), each option
//! winning over its variable. The commands that record work take them: `urd commit`,
//! `urd commit --amend`, `urd commit-files`, `urd attest` and `urd land`.
//!
//! The model is required with the id or the program given as options; the variables of an
//! id or a program without a model are not read, so that a program that starts agents may
//! set them for every command. The identity is declared, never proven: the repository
//! checks its form alone (a model is exactly `provider,family,version`), and the user's
//! token is what grants the work.

use std::ffi::OsStr;

use urd_types::agent::{Agent, AgentError, AgentId, AgentProgram, Model};

use crate::cli::ProvenanceArgs;
use crate::context::Vars;
use crate::failure::{Details, Failure};

/// The variable of the model, when `--provenance` is not given.
pub const PROVENANCE_VAR: &str = "URD_PROVENANCE";
/// The variable of the agent's id, when `--agent-id` is not given.
pub const AGENT_ID_VAR: &str = "URD_AGENT_ID";
/// The variable of the agent's program, when `--agent-program` is not given.
pub const AGENT_PROGRAM_VAR: &str = "URD_AGENT_PROGRAM";

/// The agent that `args` and `vars` name: `None` if they name no model.
///
/// # Errors
///
/// `usage`: for an id or a program given as an option without a model, and for a model,
/// an id or a program that breaks its form (or a variable that is not UTF-8), naming the
/// option or the variable it came from.
pub fn agent(args: &ProvenanceArgs, vars: &Vars) -> Result<Option<Agent>, Failure> {
    let given = |option: &Option<String>, flag: &'static str, var: &'static str| match option {
        Some(text) => Ok(Some((text.clone(), flag))),
        None => vars.get(var).map(|value| text(value, var)).transpose(),
    };
    let Some((model, from)) = given(&args.provenance, "--provenance", PROVENANCE_VAR)? else {
        if args.agent_id.is_some() || args.agent_program.is_some() {
            return Err(no_model());
        }
        return Ok(None);
    };
    let model = Model::new(&model).map_err(|error| refused(error, from))?;
    let id = match given(&args.agent_id, "--agent-id", AGENT_ID_VAR)? {
        Some((id, from)) => Some(AgentId::new(&id).map_err(|error| refused(error, from))?),
        None => None,
    };
    let program = match given(&args.agent_program, "--agent-program", AGENT_PROGRAM_VAR)? {
        Some((program, from)) => {
            Some(AgentProgram::new(&program).map_err(|error| refused(error, from))?)
        }
        None => None,
    };
    Ok(Some(Agent { model, id, program }))
}

/// The text of the variable `var`, whose value is `value`, with where it came from.
fn text(value: &OsStr, var: &'static str) -> Result<(String, &'static str), Failure> {
    value
        .to_str()
        .map(|text| (text.to_owned(), var))
        .ok_or_else(|| usage(format!("{var} is not UTF-8"), "invalid-value", var))
}

/// The failure of a part of an agent's identity that breaks its form, given by `from`.
fn refused(error: AgentError, from: &'static str) -> Failure {
    usage(format!("{from}: {error}"), "invalid-value", from)
}

/// The failure of an id or a program without a model.
fn no_model() -> Failure {
    usage(
        "an agent's id or program goes with its model, and none is given".to_owned(),
        "missing-argument",
        "--provenance",
    )
}

/// A `usage` failure of the argument `argument`.
fn usage(message: String, problem: &'static str, argument: &'static str) -> Failure {
    Failure::new(
        message,
        Some(
            "an agent names its exact model, provider,family,version, as `--provenance \
             acme,large,2.1`, with `--agent-id` and `--agent-program` if it has them"
                .to_owned(),
        ),
        Details::Usage {
            problem,
            argument: Some(argument.to_owned()),
            value: None,
            suggestions: Vec::new(),
        },
    )
}
