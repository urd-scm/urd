//! The two outputs, frozen: the documents of `version` and `help`, and of the failures of
//! lines that do not parse, as text and as JSON, with their exit codes.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use crate::support;

use support::{Failing, Ran, run};
use urd_cli::Exit;

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// What a line that only writes to standard output gives.
fn answer(out: &str) -> Ran {
    Ran {
        exit: Exit::Ok,
        out: out.to_owned(),
        err: String::new(),
    }
}

#[test]
fn version_as_text_and_as_json() {
    let text = format!("urd {VERSION}\n");
    let json = format!("{{\"schema\":\"urd.version.v1\",\"version\":\"{VERSION}\"}}\n");
    assert_eq!(run(&["version"]), answer(&text));
    assert_eq!(run(&["--version"]), answer(&text));
    assert_eq!(run(&["version", "--json"]), answer(&json));
    assert_eq!(run(&["--json", "version"]), answer(&json));
    assert_eq!(run(&["--json", "--version"]), answer(&json));
}

const HELP: &str = "\
Version control for people and for programs

Usage: urd [OPTIONS] [COMMAND]

Commands:
  init          Make a repository, its working copy the current directory or DIR
  status        Show which files differ from the head, and what can't be tracked
  commit        Record the changes of the working copy, or of some paths, as a changeset, the new head
  log           Show the history: changesets and their ancestors, each before its parents
  show          Show a changeset, and what it changed against its first parent
  diff          Show what differs between two changesets, or between one and the files on disk
  cat           Print the bytes of a file of a changeset
  ls            List a directory of a changeset
  refs          List the refs, each with its changeset and the rules a land onto it keeps
  ref           Show or set the rules of a ref: what a land onto it needs
  tags          List the tags, each with its changeset, and who made an annotated one, when and why
  attest        Vouch for a changeset's change, or its tree, as an approval or a pass of CI; or revoke such an attestation
  attestations  List the attestations of a changeset's change and of its tree
  attach        Attach a file, such as a plan, to the working copy's workspace, a change or the repository; or write one back, list its versions, remove it or redact it
  attachments   List the attachments of the working copy's workspace, a change or the repository; or the log of attachments
  import        Import a history from another system, or check an import again
  export        Write refs and tags, and their history, as a stream that `git fast-import` reads, or to a repository of git as its own objects
  remote        Name the servers the repository is on: add, remove, change or list its remotes
  login         Sign in to a server with an SSH key, or keep a token read on standard input
  logout        Forget the token kept for a server
  key           Add, list or remove the SSH keys a user signs in with, on a server
  publish       Send the repository to a server, check it there, then work through the server
  clone         Make a working copy of a repository on a server, in a workspace of its own
  sync          Move the working copy to the head of the workspace or the ref it follows on the server
  resolve       Settle the conflicts of the head where they are held, or list them
  unmount       End a virtual working copy: unmount it, and forget it with what it holds
  redirect      Serve paths of a virtual working copy, as a build's output, from folders on the local disk
  ws            Make, list, show, watch, delete or bring back workspaces, set the ref their work goes onto or when they expire, and read their logs
  switch        Follow another workspace, or a ref, with the files of its head
  undo          Put the workspace back where it was before its last move, the files with it
  restore       Put the workspace back to a version of its log, the files with it
  promote       Move a ref forward to a changeset that descends from its head
  revert        Take back the changes of a changeset by a new one on the workspace, the files with it
  graft         Make the changes of a changeset again by a new one on the workspace, the files with it
  commit-files  Commit files given whole on a workspace, without a working copy
  region        Set, list, show or remove regions, folders only their people read and write, and read their log
  node          Run the daemon of this machine: one cache of objects for all its working copies
  version       Print the version of urd
  help          Print the help of urd or of a command; with --json, the commands as data
  land          Land the stack of the workspace onto a ref, rebased onto its head, the files following

Options:
      --json              Answer with one JSON document, for a program, instead of text
  -R, --repository <DIR>  The top of the working copy, instead of searching up from the working directory
  -h, --help              Print help
      --version           Print the version

Topics:
  urd help revisions  How a command names a changeset: @, an id, a ref, a tag, git#ID
";

const HELP_OF_VERSION: &str = "\
Print the version of urd

Usage: urd version [OPTIONS]

Options:
      --json              Answer with one JSON document, for a program, instead of text
  -R, --repository <DIR>  The top of the working copy, instead of searching up from the working directory
  -h, --help              Print help
      --version           Print the version
";

#[test]
fn help_as_text() {
    assert_eq!(run(&["help"]), answer(HELP));
    assert_eq!(run(&["--help"]), answer(HELP));
    assert_eq!(run(&["-h"]), answer(HELP));
    assert_eq!(run(&["help", "version"]), answer(HELP_OF_VERSION));
    assert_eq!(run(&["version", "--help"]), answer(HELP_OF_VERSION));
    assert_eq!(run(&["-R", "version", "--help"]), answer(HELP));
    assert_eq!(
        run(&["-Rversion", "version", "-h"]),
        answer(HELP_OF_VERSION)
    );
}

/// The options every command accepts, as `urd help --json` lists them, at the top.
const GLOBAL_OPTIONS: &str = concat!(
    r#"{"long":"json","short":null,"value":null,"required":false,"repeats":false,"global":true,"help":"Answer with one JSON document, for a program, instead of text"},"#,
    r#"{"long":"repository","short":"R","value":"DIR","required":false,"repeats":false,"global":true,"help":"The top of the working copy, instead of searching up from the working directory"},"#,
    r#"{"long":"help","short":"h","value":null,"required":false,"repeats":false,"global":true,"help":"Print help"},"#,
    r#"{"long":"version","short":null,"value":null,"required":false,"repeats":false,"global":true,"help":"Print the version"}"#,
);

const INIT_NODE: &str = concat!(
    r#"{"name":"init","about":"Make a repository, its working copy the current directory or DIR","options":[],"#,
    r#""arguments":[{"name":"DIR","required":false,"repeats":false,"help":"The top of the working copy, made if missing"}],"commands":[]}"#,
);

const STATUS_NODE: &str = concat!(
    r#"{"name":"status","about":"Show which files differ from the head, and what can't be "#,
    r#"tracked","options":[{"long":"since","short":null,"value":"TOKEN","required":false,"repeats":false,"global":false,"help":"Only the files that changed since the status that gave TOKEN (a virtual working copy)"}],"arguments":[],"commands":[]}"#,
);

const COMMIT_NODE: &str = concat!(
    r#"{"name":"commit","about":"Record the changes of the working copy, or of some paths, as a changeset, the new head","options":["#,
    r#"{"long":"message","short":"m","value":"MESSAGE","required":false,"repeats":true,"global":false,"help":"The message: each -m is a paragraph; with --amend, the new message, the old one kept if none is given"},"#,
    r#"{"long":"amend","short":null,"value":null,"required":false,"repeats":false,"global":false,"help":"Fold the changes into the head instead, as a new version of it that keeps its change id"},"#,
    r#"{"long":"into","short":null,"value":"REVISION","required":false,"repeats":false,"global":false,"help":"With --amend, fold them into this changeset of the workspace's stack instead of the head: a revision, or the start of a change id; the changesets above it are rebased onto the new version"},"#,
    r#"{"long":"onto","short":null,"value":"REF","required":false,"repeats":false,"global":false,"help":"With --amend, the ref the stack lands onto, whose changesets are never amended: `main` if not given, when there is one"},"#,
    r#"{"long":"provenance","short":null,"value":"MODEL","required":false,"repeats":false,"global":false,"help":"An agent doing this for the user gives its model, exactly provider,family,version, as acme,large,2.1, each time: declared, not proven. `URD_PROVENANCE` if not given"},"#,
    r#"{"long":"agent-id","short":null,"value":"ID","required":false,"repeats":false,"global":false,"help":"With a model, the agent's id, which tells two agents of one user apart. `URD_AGENT_ID` if not given"},"#,
    r#"{"long":"agent-program","short":null,"value":"PROGRAM","required":false,"repeats":false,"global":false,"help":"With a model, the agent's program and its version, as acme-cli/3.1. `URD_AGENT_PROGRAM` if not given"}],"#,
    r#""arguments":[{"name":"PATH","required":false,"repeats":true,"help":"Record the changes of these files and folders only, each from the working directory: every change if none is given"}],"commands":[]}"#,
);

const LOG_NODE: &str = concat!(
    r#"{"name":"log","about":"Show the history: changesets and their ancestors, each before its parents","options":["#,
    r#"{"long":"exclude","short":null,"value":"REVISION","required":false,"repeats":true,"global":false,"help":"Leave out this changeset and its ancestors"},"#,
    r#"{"long":"limit","short":null,"value":"N","required":false,"repeats":false,"global":false,"help":"Give at most N changesets"}],"#,
    r#""arguments":[{"name":"REVISION","required":false,"repeats":true,"help":"The changesets to start from, with their ancestors: @ if none is given"}],"commands":[]}"#,
);

/// The options `--after`, `--limit` and `--context` of `show` and `diff`.
const PATCH_OPTIONS: &str = concat!(
    r#"{"long":"after","short":null,"value":"PATH","required":false,"repeats":false,"global":false,"help":"Show the files after this path only, a path from the top"},"#,
    r#"{"long":"limit","short":null,"value":"N","required":false,"repeats":false,"global":false,"help":"Show at most N files"},"#,
    r#"{"long":"context","short":null,"value":"N","required":false,"repeats":false,"global":false,"help":"Show N unchanged lines around each change, instead of 3"}"#,
);

const SHOW_NODE_START: &str = r#"{"name":"show","about":"Show a changeset, and what it changed against its first parent","options":["#;

const SHOW_NODE_END: &str = concat!(
    r#",{"long":"versions","short":null,"value":null,"required":false,"repeats":false,"#,
    r#""global":false,"help":"Show the versions of its change instead, oldest first: the commit, "#,
    r#"each amend, each rebase and the land, each with the version it came from"}"#,
    r#"],"arguments":[{"name":"REVISION","required":false,"repeats":false,"help":"The changeset to show: @ if none is given"}],"commands":[]}"#,
);

const DIFF_NODE_START: &str = concat!(
    r#"{"name":"diff","about":"Show what differs between two changesets, or between one and the files on disk","options":["#,
    r#"{"long":"from","short":null,"value":"REVISION","required":false,"repeats":false,"global":false,"help":"The old side: @ if not given"},"#,
    r#"{"long":"to","short":null,"value":"REVISION","required":false,"repeats":false,"global":false,"help":"The new side: the files on disk if not given"},"#,
);

const DIFF_NODE_END: &str = r#"],"arguments":[],"commands":[]}"#;

const CAT_NODE: &str = concat!(
    r#"{"name":"cat","about":"Print the bytes of a file of a changeset","options":[],"#,
    r#""arguments":[{"name":"REVISION:PATH","required":true,"repeats":false,"help":"The file: a revision, `:`, and its path from the top"}],"commands":[]}"#,
);

const LS_NODE: &str = concat!(
    r#"{"name":"ls","about":"List a directory of a changeset","options":["#,
    r#"{"long":"recursive","short":"r","value":null,"required":false,"repeats":false,"global":false,"help":"List every file below the directory, instead of its entries"},"#,
    r#"{"long":"after","short":null,"value":"PATH","required":false,"repeats":false,"global":false,"help":"List the entries after this path only, a path from the top"},"#,
    r#"{"long":"limit","short":null,"value":"N","required":false,"repeats":false,"global":false,"help":"List at most N entries"}],"#,
    r#""arguments":[{"name":"REVISION[:PATH]","required":false,"repeats":false,"help":"The directory: a revision (@ if none is given), then `:` and its path from the top"}],"commands":[]}"#,
);

const REFS_NODE: &str = concat!(
    r#"{"name":"refs","about":"List the refs, each with its changeset and the rules a land onto it keeps","options":["#,
    r#"{"long":"after","short":null,"value":"NAME","required":false,"repeats":false,"global":false,"help":"List the refs after this name only"},"#,
    r#"{"long":"limit","short":null,"value":"N","required":false,"repeats":false,"global":false,"help":"List at most N refs"}],"#,
    r#""arguments":[],"commands":[]}"#,
);

const REF_NODE: &str = concat!(
    r#"{"name":"ref","about":"Show or set the rules of a ref: what a land onto it needs","options":[],"arguments":[],"commands":["#,
    r#"{"name":"rules","about":"Show the rules a land onto a ref keeps, or set them: with no option, show them","options":["#,
    r#"{"long":"tested","short":null,"value":null,"required":false,"repeats":false,"global":false,"help":"Lands need an attestation of the tree the ref moves to"},"#,
    r#"{"long":"ci-kind","short":null,"value":"KIND","required":false,"repeats":false,"global":false,"help":"The kind of attestation of the tree that --tested needs: ci if absent"},"#,
    r#"{"long":"ci-by","short":null,"value":"USER","required":false,"repeats":true,"global":false,"help":"A user whose attestations of the tree count for --tested; given again, the users add up, and replace those set before"},"#,
    r#"{"long":"no-tested","short":null,"value":null,"required":false,"repeats":false,"global":false,"help":"Lands need no attestation of a tree"},"#,
    r#"{"long":"approvals","short":null,"value":"N","required":false,"repeats":false,"global":false,"help":"Each changeset that changes a covered path needs N approvals by users who write the repository"},"#,
    r#"{"long":"approval-kind","short":null,"value":"KIND","required":false,"repeats":false,"global":false,"help":"The kind of attestation that counts as an approval: approval if absent"},"#,
    r#"{"long":"approval-path","short":null,"value":"PATH","required":false,"repeats":true,"global":false,"help":"Only changesets that change a path under this one need approvals; given again, the paths add up, and replace those set before"},"#,
    r#"{"long":"approver","short":null,"value":"USER","required":false,"repeats":true,"global":false,"help":"Only this user's approvals count; given again, the users add up, and replace those set before"},"#,
    r#"{"long":"no-approvals","short":null,"value":null,"required":false,"repeats":false,"global":false,"help":"Lands need no approvals"},"#,
    r#"{"long":"self-refused","short":null,"value":null,"required":false,"repeats":false,"global":false,"help":"The approvals of a changeset's own people (its author, its workspace's owner, its lander, their agents) do not count"},"#,
    r#"{"long":"no-self-refused","short":null,"value":null,"required":false,"repeats":false,"global":false,"help":"The approvals of a changeset's own people count: the default"},"#,
    r#"{"long":"approve-by","short":null,"value":"[USER=]WHO","required":false,"repeats":true,"global":false,"help":"Whose approvals count: person, agent or either, for everyone, or USER=WHO for one user; given again, the entries add up, and with --approve-model replace those set before"},"#,
    r#"{"long":"approve-model","short":null,"value":"[USER=]MODEL","required":false,"repeats":true,"global":false,"help":"A model whose agents' approvals count, provider,family,version, a + after it for that version or a later one: for everyone, or USER=MODEL for one user; given again, the models add up"},"#,
    r#"{"long":"no-approve-by","short":null,"value":null,"required":false,"repeats":false,"global":false,"help":"Anyone who writes approves, the person or an agent of any model: the default"},"#,
    r#"{"long":"approval-counting","short":null,"value":"HOW","required":false,"repeats":false,"global":false,"help":"How approvals count: per-identity (the person and each agent once; the default) or per-person (each user once)"},"#,
    r#"{"long":"strict","short":null,"value":null,"required":false,"repeats":false,"global":false,"help":"A file both the stack and the ref changed is refused, never merged"},"#,
    r#"{"long":"no-strict","short":null,"value":null,"required":false,"repeats":false,"global":false,"help":"Files both sides changed may be merged on the server again"},"#,
    r#"{"long":"squash","short":null,"value":null,"required":false,"repeats":false,"global":false,"help":"Lands must be squashed"},"#,
    r#"{"long":"no-squash","short":null,"value":null,"required":false,"repeats":false,"global":false,"help":"Lands need not be squashed"}],"#,
    r#""arguments":[{"name":"REF","required":true,"repeats":false,"help":"The ref"}],"commands":[]}]}"#,
);

const TAGS_NODE: &str = concat!(
    r#"{"name":"tags","about":"List the tags, each with its changeset, and who made an annotated one, when and why","options":["#,
    r#"{"long":"after","short":null,"value":"NAME","required":false,"repeats":false,"global":false,"help":"List the tags after this name only"},"#,
    r#"{"long":"limit","short":null,"value":"N","required":false,"repeats":false,"global":false,"help":"List at most N tags"}],"#,
    r#""arguments":[],"commands":[]}"#,
);

const ATTEST_NODE: &str = concat!(
    r#"{"name":"attest","about":"Vouch for a changeset's change, or its tree, as an approval or a pass of CI; or revoke such an attestation","options":["#,
    r#"{"long":"tree-id","short":null,"value":"TREE","required":false,"repeats":false,"global":false,"help":"Attest the tree of this id instead, as a refused land onto a tested ref names it"},"#,
    r#"{"long":"kind","short":null,"value":"KIND","required":false,"repeats":false,"global":false,"help":"The kind of attestation: a name such as approval, ci/linux or security-review"},"#,
    r#"{"long":"tree","short":null,"value":null,"required":false,"repeats":false,"global":false,"help":"Attest the changeset's tree, its exact files, instead of its change"},"#,
    r#"{"long":"note","short":null,"value":"TEXT","required":false,"repeats":false,"global":false,"help":"What to say of it, at most 4 KiB"},"#,
    r#"{"long":"expires","short":null,"value":"WHEN","required":false,"repeats":false,"global":false,"help":"When it stops holding: a span from now, as 7d, or a time, as 2027-01-31"},"#,
    r#"{"long":"revoke","short":null,"value":null,"required":false,"repeats":false,"global":false,"help":"Revoke the attestation of this kind instead: it stays, marked revoked"},"#,
    r#"{"long":"by","short":null,"value":"USER","required":false,"repeats":false,"global":false,"help":"With --revoke, the author of the attestation, if not the caller"},"#,
    r#"{"long":"provenance","short":null,"value":"MODEL","required":false,"repeats":false,"global":false,"help":"An agent doing this for the user gives its model, exactly provider,family,version, as acme,large,2.1, each time: declared, not proven. `URD_PROVENANCE` if not given"},"#,
    r#"{"long":"agent-id","short":null,"value":"ID","required":false,"repeats":false,"global":false,"help":"With a model, the agent's id, which tells two agents of one user apart. `URD_AGENT_ID` if not given"},"#,
    r#"{"long":"agent-program","short":null,"value":"PROGRAM","required":false,"repeats":false,"global":false,"help":"With a model, the agent's program and its version, as acme-cli/3.1. `URD_AGENT_PROGRAM` if not given"}],"#,
    r#""arguments":[{"name":"REVISION","required":false,"repeats":false,"help":"The changeset whose change, or tree, to attest"}],"commands":[]}"#,
);

const ATTESTATIONS_NODE: &str = concat!(
    r#"{"name":"attestations","about":"List the attestations of a changeset's change and of its tree","options":[],"#,
    r#""arguments":[{"name":"REVISION","required":false,"repeats":false,"help":"The changeset: @ if none is given"}],"commands":[]}"#,
);

const ATTACH_NODE: &str = r#"{"name":"attach","about":"Attach a file, such as a plan, to the working copy's workspace, a change or the repository; or write one back, list its versions, remove it or redact it","options":[{"long":"kind","short":null,"value":"KIND","required":false,"repeats":false,"global":false,"help":"The kind: a name such as plan, notes or context; plan for a file attached, and the one that holds the name otherwise"},{"long":"name","short":null,"value":"NAME","required":false,"repeats":false,"global":false,"help":"Its name, a path such as plans/next.md: the file's name if absent"},{"long":"change","short":null,"value":"REVISION","required":false,"repeats":false,"global":false,"help":"Of the change of this changeset, by its change id, which amends and rebases keep"},{"long":"workspace","short":null,"value":"NAME","required":false,"repeats":false,"global":false,"help":"Of this workspace, not the working copy's"},{"long":"repo","short":null,"value":null,"required":false,"repeats":false,"global":false,"help":"Of the repository"},{"long":"show","short":null,"value":"NAME","required":false,"repeats":false,"global":false,"help":"Write the bytes of the attachment of this name instead"},{"long":"at","short":null,"value":"VERSION","required":false,"repeats":false,"global":false,"help":"With --show, the bytes as of this version, as --history lists them, not the current ones"},{"long":"history","short":null,"value":"NAME","required":false,"repeats":false,"global":false,"help":"List the versions of the attachment of this name instead, newest first"},{"long":"remove","short":null,"value":"NAME","required":false,"repeats":false,"global":false,"help":"Remove the attachment of this name instead"},{"long":"redact","short":null,"value":"NAME","required":false,"repeats":false,"global":false,"help":"Redact the attachment of this name instead: remove it and delete its bytes"},{"long":"reason","short":null,"value":"TEXT","required":false,"repeats":false,"global":false,"help":"With --redact, why, kept in the log: at most 4 KiB"}],"arguments":[{"name":"FILE","required":false,"repeats":false,"help":"The file to attach"}],"commands":[]}"#;

const ATTACHMENTS_NODE: &str = r#"{"name":"attachments","about":"List the attachments of the working copy's workspace, a change or the repository; or the log of attachments","options":[{"long":"change","short":null,"value":"REVISION","required":false,"repeats":false,"global":false,"help":"Of the change of this changeset, by its change id, which amends and rebases keep"},{"long":"workspace","short":null,"value":"NAME","required":false,"repeats":false,"global":false,"help":"Of this workspace, not the working copy's"},{"long":"repo","short":null,"value":null,"required":false,"repeats":false,"global":false,"help":"Of the repository"},{"long":"kind","short":null,"value":"KIND","required":false,"repeats":false,"global":false,"help":"Of this kind alone"},{"long":"log","short":null,"value":null,"required":false,"repeats":false,"global":false,"help":"List the log of attachments instead, oldest first: each set, removal, redaction and deletion of a workspace with its attachments, of every subject unless one is named"},{"long":"limit","short":null,"value":"N","required":false,"repeats":false,"global":false,"help":"With --log, list at most N entries"},{"long":"after","short":null,"value":"SEQUENCE","required":false,"repeats":false,"global":false,"help":"With --log, list the entries after this sequence only"}],"arguments":[],"commands":[]}"#;

const IMPORT_NODE: &str = concat!(
    r#"{"name":"import","about":"Import a history from another system, or check an import again","options":[],"arguments":[],"commands":["#,
    r#"{"name":"git","about":"Import the branches and tags of a repository of git, and their history","options":["#,
    r#"{"long":"ref","short":null,"value":"BRANCH[=NAME]","required":false,"repeats":true,"global":false,"help":"Import this branch (its name after `refs/heads/`), as NAME if given; given once or more, only the branches given"},"#,
    r#"{"long":"tag","short":null,"value":"TAG[=NAME]","required":false,"repeats":true,"global":false,"help":"Import this tag (its name after `refs/tags/`), as NAME if given; given once or more, only the tags given"},"#,
    r#"{"long":"no-tags","short":null,"value":null,"required":false,"repeats":false,"global":false,"help":"Import no tag"},"#,
    r#"{"long":"source","short":null,"value":"NAME","required":false,"repeats":false,"global":false,"help":"The name of the source, under which the import keeps which commit became which changeset"},"#,
    r#"{"long":"readers","short":null,"value":"N","required":false,"repeats":false,"global":false,"help":"How many processes of git read the repository at once"}],"#,
    r#""arguments":[{"name":"PATH","required":true,"repeats":false,"help":"The repository of git: the top of its working directory, or a bare repository"}],"commands":[]},"#,
    r#"{"name":"stream","about":"Import the history a `fast-import` stream holds, from git or any other system","options":["#,
    r#"{"long":"source","short":null,"value":"NAME","required":true,"repeats":false,"global":false,"help":"The name of the source, under which the import keeps which commit became which changeset"},"#,
    r#"{"long":"ref","short":null,"value":"BRANCH[=NAME]","required":false,"repeats":true,"global":false,"help":"Import this branch (its name after `refs/heads/`), as NAME if given; given once or more, only the branches given"},"#,
    r#"{"long":"tag","short":null,"value":"TAG[=NAME]","required":false,"repeats":true,"global":false,"help":"Import this tag (its name after `refs/tags/`), as NAME if given; given once or more, only the tags given"},"#,
    r#"{"long":"no-tags","short":null,"value":null,"required":false,"repeats":false,"global":false,"help":"Import no tag"},"#,
    r#"{"long":"import-marks","short":null,"value":"FILE","required":false,"repeats":false,"global":false,"help":"Start from the marks of FILE, which --export-marks wrote"},"#,
    r#"{"long":"export-marks","short":null,"value":"FILE","required":false,"repeats":false,"global":false,"help":"Write the marks to FILE at the end, for the next stream"}],"#,
    r#""arguments":[{"name":"FILE","required":false,"repeats":false,"help":"The stream; standard input if none is given"}],"commands":[]},"#,
    r#"{"name":"verify","about":"Check an import again","options":[],"arguments":[],"commands":["#,
    r#"{"name":"git","about":"Check each commit imported from a repository of git by the id of its tree","options":["#,
    r#"{"long":"source","short":null,"value":"NAME","required":false,"repeats":false,"global":false,"help":"The name of the source of the import"},"#,
    r#"{"long":"sample","short":null,"value":"N","required":false,"repeats":false,"global":false,"help":"Check N commits drawn over the whole history, instead of all"},"#,
    r#"{"long":"seed","short":null,"value":"SEED","required":false,"repeats":false,"global":false,"help":"The seed of the sample's draw: the same seed draws the same commits"}],"#,
    r#""arguments":[{"name":"PATH","required":true,"repeats":false,"help":"The repository of git the import came from"}],"commands":[]}]}]}"#,
);

const EXPORT_NODE: &str = concat!(
    r#"{"name":"export","about":"Write refs and tags, and their history, as a stream that `git fast-import` reads, or to a repository of git as its own objects","options":["#,
    r#"{"long":"ref","short":null,"value":"NAME[=BRANCH]","required":false,"repeats":true,"global":false,"help":"Export this ref, as the branch BRANCH of git if given; given once or more, only the refs and tags given"},"#,
    r#"{"long":"tag","short":null,"value":"NAME","required":false,"repeats":true,"global":false,"help":"Export this tag; given once or more, only the refs and tags given"},"#,
    r#"{"long":"output","short":"o","value":"FILE","required":false,"repeats":false,"global":false,"help":"Write the stream to FILE, instead of standard output"},"#,
    r#"{"long":"report-only","short":null,"value":null,"required":false,"repeats":false,"global":false,"help":"Write no stream, only the report"},"#,
    r#"{"long":"exact","short":null,"value":null,"required":false,"repeats":false,"global":false,"help":"Fail, before anything is written, if a commit, a ref or a tag would not come back with the id it had"},"#,
    r#"{"long":"report-file","short":null,"value":"FILE","required":false,"repeats":false,"global":false,"help":"Write each commit that would come back with another id to FILE, one JSON object a line"},"#,
    r#"{"long":"has","short":null,"value":"CHANGESET=GIT-ID","required":false,"repeats":true,"global":false,"help":"The target has this changeset already, as the commit GIT-ID: neither it nor its ancestors are written"}],"#,
    r#""arguments":[],"commands":["#,
    r#"{"name":"git","about":"Write refs and tags, and their history, to a repository of git as its own objects: every commit, tree, blob and tag at the id it had","options":["#,
    r#"{"long":"ref","short":null,"value":"NAME[=BRANCH]","required":false,"repeats":true,"global":false,"help":"Export this ref, as the branch BRANCH of git if given; given once or more, only the refs and tags given"},"#,
    r#"{"long":"tag","short":null,"value":"NAME","required":false,"repeats":true,"global":false,"help":"Export this tag; given once or more, only the refs and tags given"},"#,
    r#"{"long":"has","short":null,"value":"CHANGESET=GIT-ID","required":false,"repeats":true,"global":false,"help":"The repository has this changeset already, as the commit GIT-ID: neither it nor its ancestors are written"},"#,
    r#"{"long":"source","short":null,"value":"NAME","required":false,"repeats":false,"global":false,"help":"The source whose map says which changesets the commits of the repository's branches and tags are: they and their ancestors are not written"}],"#,
    r#""arguments":[{"name":"PATH","required":true,"repeats":false,"help":"The repository of git: the top of its working directory, or a bare repository, made bare if nothing is there"}],"commands":[]}]}"#,
);

const REMOTE_NODE: &str = r#"{"name":"remote","about":"Name the servers the repository is on: add, remove, change or list its remotes","options":[],"arguments":[],"commands":[{"name":"add","about":"Name a repository on a server: its base URL, as in `https://host/name`","options":[],"arguments":[{"name":"NAME","required":true,"repeats":false,"help":"The remote's name: letters, digits, `-` and `_`"},{"name":"URL","required":true,"repeats":false,"help":"The repository's URL"}],"commands":[]},{"name":"remove","about":"Forget a remote","options":[],"arguments":[{"name":"NAME","required":true,"repeats":false,"help":"The remote's name"}],"commands":[]},{"name":"set-url","about":"Give a remote a new URL, as when its repository moved to a new name on its server","options":[],"arguments":[{"name":"NAME","required":true,"repeats":false,"help":"The remote's name"},{"name":"URL","required":true,"repeats":false,"help":"The repository's new URL"}],"commands":[]},{"name":"list","about":"List the remotes, and which is the repository's server","options":[],"arguments":[],"commands":[]}]}"#;

const LOGIN_NODE: &str = concat!(
    r#"{"name":"login","about":"Sign in to a server with an SSH key, or keep a token read on standard input","options":["#,
    r#"{"long":"user","short":null,"value":"NAME","required":false,"repeats":false,"global":false,"help":"The user to sign in as: the one of the last sign-in at the server if none is given"},"#,
    r#"{"long":"key","short":null,"value":"FILE","required":false,"repeats":false,"global":false,"help":"The SSH key that signs: a private key, or a public key the agent holds; else the key of the last sign-in, the agent's keys, then those of ~/.ssh"},"#,
    r#"{"long":"token","short":null,"value":null,"required":false,"repeats":false,"global":false,"help":"Keep a token read on standard input instead of signing in"}],"#,
    r#""arguments":[{"name":"REMOTE|URL","required":true,"repeats":false,"help":"The server: a remote's name, or a URL of a repository on it"}],"commands":[]}"#,
);

const LOGOUT_NODE: &str = r#"{"name":"logout","about":"Forget the token kept for a server","options":[],"arguments":[{"name":"REMOTE|URL","required":true,"repeats":false,"help":"The server: a remote's name, or a URL of a repository on it"}],"commands":[]}"#;

const KEY_NODE: &str = concat!(
    r#"{"name":"key","about":"Add, list or remove the SSH keys a user signs in with, on a server","options":[],"arguments":[],"commands":["#,
    r#"{"name":"add","about":"Add a key to the user of the last sign-in, with the proof of a key it holds; or to another user, with a token that manages it","options":["#,
    r#"{"long":"user","short":null,"value":"NAME","required":false,"repeats":false,"global":false,"help":"The user to add it to, with a token that manages the user: no proof is made"},"#,
    r#"{"long":"key","short":null,"value":"FILE","required":false,"repeats":false,"global":false,"help":"The key that proves the user holds one already: the key of the last sign-in if none is given"}],"#,
    r#""arguments":[{"name":"REMOTE|URL","required":true,"repeats":false,"help":"The server: a remote's name, or a URL of a repository on it"},{"name":"FILE","required":true,"repeats":false,"help":"The key: its public key, or its private key with the public key beside it"}],"commands":[]},"#,
    r#"{"name":"list","about":"List the keys of the user of the token, or of another user","options":["#,
    r#"{"long":"user","short":null,"value":"NAME","required":false,"repeats":false,"global":false,"help":"The user, with a token that may see it"}],"#,
    r#""arguments":[{"name":"REMOTE|URL","required":true,"repeats":false,"help":"The server: a remote's name, or a URL of a repository on it"}],"commands":[]},"#,
    r#"{"name":"remove","about":"Remove a key of the user of the last sign-in, a lost one say, with the proof of another; or of another user, with a token that manages it","options":["#,
    r#"{"long":"user","short":null,"value":"NAME","required":false,"repeats":false,"global":false,"help":"The user to remove it from, with a token that manages the user: no proof is made"},"#,
    r#"{"long":"key","short":null,"value":"FILE","required":false,"repeats":false,"global":false,"help":"Another key of the user that proves it is the user's, and reaches at least as far: the key of the last sign-in if none is given"}],"#,
    r#""arguments":[{"name":"REMOTE|URL","required":true,"repeats":false,"help":"The server: a remote's name, or a URL of a repository on it"},{"name":"FINGERPRINT","required":true,"repeats":false,"help":"The key's fingerprint, as `urd key list` and `ssh-keygen -l` print it"}],"commands":[]}]}"#,
);

const PUBLISH_NODE: &str = r#"{"name":"publish","about":"Send the repository to a server, check it there, then work through the server","options":[{"long":"ref","short":null,"value":"NAME","required":false,"repeats":false,"global":false,"help":"Follow this ref on the server instead of a workspace, made at the head if the repository has no ref of that name"},{"long":"workspace","short":null,"value":"NAME","required":false,"repeats":false,"global":false,"help":"Follow this workspace on the server, made at the head if it is not there, instead of one of the user's own"}],"arguments":[{"name":"REMOTE","required":false,"repeats":false,"help":"The remote to publish to: the only one if none is named"}],"commands":[]}"#;

const CLONE_NODE: &str = r#"{"name":"clone","about":"Make a working copy of a repository on a server, in a workspace of its own","options":[{"long":"materialized","short":null,"value":null,"required":false,"repeats":false,"global":false,"help":"Write the files of the head in the working copy, instead of a virtual working copy that the machine's daemon mounts, its files fetched as they are read (Linux)"},{"long":"ref","short":null,"value":"NAME","required":false,"repeats":false,"global":false,"help":"Follow this ref instead of a workspace"},{"long":"workspace","short":null,"value":"NAME","required":false,"repeats":false,"global":false,"help":"Follow this workspace, which must be there, instead of one of the user's own made at the head of `main`"},{"long":"backend","short":null,"value":"BACKEND","required":false,"repeats":false,"global":false,"help":"How the daemon serves the virtual working copy: `fuse`, the default, or `nfs` (NFS version 3 on the loopback, which mounting takes root for)"},{"long":"allow-root","short":null,"value":null,"required":false,"repeats":false,"global":false,"help":"Let root enter the mount, as a container runtime run as root needs: Urd's privileged helper makes it, if its administrator allows it; every other user is refused"}],"arguments":[{"name":"URL","required":true,"repeats":false,"help":"The repository's URL, as in `https://host/name`"},{"name":"DIR","required":false,"repeats":false,"help":"The top of the working copy: the last name of the URL if none is given"}],"commands":[]}"#;

const SYNC_NODE: &str = r#"{"name":"sync","about":"Move the working copy to the head of the workspace or the ref it follows on the server","options":[{"long":"onto","short":null,"value":"REF","required":false,"repeats":false,"global":false,"help":"In a working copy that follows a workspace, the ref the server rebases its stack onto when the ref moved past its base: the workspace's own if not given, else `main`"}],"arguments":[],"commands":[]}"#;
const RESOLVE_NODE: &str = r#"{"name":"resolve","about":"Settle the conflicts of the head where they are held, or list them","options":[{"long":"take","short":null,"value":"SIDE","required":false,"repeats":false,"global":false,"help":"Settle each with that side's file instead of the working copy's"},{"long":"force","short":null,"value":null,"required":false,"repeats":false,"global":false,"help":"Take a file that still holds markers, or a conflict whose side files are still there, as it stands"},{"long":"list","short":null,"value":null,"required":false,"repeats":false,"global":false,"help":"List the conflicts left instead, with why the other side changed them"}],"arguments":[{"name":"PATH","required":false,"repeats":true,"help":"The conflicted paths to settle, or a side file of one, each from the working directory: every conflicted path if none is given"}],"commands":[]}"#;

const UNMOUNT_NODE: &str = r#"{"name":"unmount","about":"End a virtual working copy: unmount it, and forget it with what it holds","options":[{"long":"discard","short":null,"value":null,"required":false,"repeats":false,"global":false,"help":"Forget its changes too: else a working copy with changes is not unmounted"}],"arguments":[{"name":"DIR","required":false,"repeats":false,"help":"The top of the virtual working copy: the one the working directory is in if none is given"}],"commands":[]}"#;

const REDIRECT_NODE: &str = r#"{"name":"redirect","about":"Serve paths of a virtual working copy, as a build's output, from folders on the local disk","options":[],"arguments":[],"commands":[{"name":"add","about":"Show a path as a link to a folder on the local disk: nothing under it is a change","options":[{"long":"kind","short":null,"value":"KIND","required":false,"repeats":false,"global":false,"help":"How the mount shows it: `link`, the default, or `bind`, an ordinary folder on which Urd's privileged helper binds the folder (a link where there is none)"}],"arguments":[{"name":"PATH","required":true,"repeats":false,"help":"The path, from the working directory: one the working copy holds nothing at"}],"commands":[]},{"name":"remove","about":"Show a path as the working copy holds it again","options":[{"long":"discard","short":null,"value":null,"required":false,"repeats":false,"global":false,"help":"Remove its folder too, with what it holds: else it is kept"}],"arguments":[{"name":"PATH","required":true,"repeats":false,"help":"The path, from the working directory"}],"commands":[]},{"name":"list","about":"List the redirected paths, each with its folder","options":[],"arguments":[],"commands":[]}]}"#;

const WS_NODE: &str = r#"{"name":"ws","about":"Make, list, show, watch, delete or bring back workspaces, set the ref their work goes onto or when they expire, and read their logs","options":[],"arguments":[],"commands":[{"name":"new","about":"Make a workspace, the user's own, at a changeset: @ if none is given","options":[{"long":"from","short":null,"value":"REVISION","required":false,"repeats":false,"global":false,"help":"The changeset it starts at: a ref named here is the one its work goes onto"},{"long":"onto","short":null,"value":"REF","required":false,"repeats":false,"global":false,"help":"The ref its work goes onto, which `urd sync` and `urd land` take when not given one: the ref `--from` names if not given"},{"long":"expires","short":null,"value":"SPAN","required":false,"repeats":false,"global":false,"help":"Drop it once this long has passed, as `30d`: in minutes (m), hours (h), days (d) or weeks (w). It never expires if not given"}],"arguments":[{"name":"NAME","required":true,"repeats":false,"help":"The workspace's name: lowercase letters, digits, `.`, `_` and `-`"}],"commands":[]},{"name":"list","about":"List the workspaces, each with its owner, its head, its size and its last use","options":[{"long":"mine","short":null,"value":null,"required":false,"repeats":false,"global":false,"help":"List the user's own only"},{"long":"unused-for","short":null,"value":"SPAN","required":false,"repeats":false,"global":false,"help":"List those whose head has not moved for this long only, as `30d`"},{"long":"after","short":null,"value":"NAME","required":false,"repeats":false,"global":false,"help":"List the workspaces after this name only"},{"long":"limit","short":null,"value":"N","required":false,"repeats":false,"global":false,"help":"List at most N workspaces"}],"arguments":[],"commands":[]},{"name":"show","about":"Show a workspace: the one the working copy follows if none is named","options":[],"arguments":[{"name":"NAME","required":false,"repeats":false,"help":"The workspace"}],"commands":[]},{"name":"set-onto","about":"Set the ref a workspace's work goes onto, which `urd sync` and `urd land` take when not given one","options":[],"arguments":[{"name":"NAME","required":true,"repeats":false,"help":"The workspace"},{"name":"REF","required":true,"repeats":false,"help":"The ref, which the repository must have"}],"commands":[]},{"name":"log","about":"Show the log of a workspace, its newest version first: every move of its head","options":[{"long":"before","short":null,"value":"VERSION","required":false,"repeats":false,"global":false,"help":"Show the versions before this one only"},{"long":"limit","short":null,"value":"N","required":false,"repeats":false,"global":false,"help":"Show at most N versions"}],"arguments":[{"name":"NAME","required":false,"repeats":false,"help":"The workspace: the one the working copy follows if none is named"}],"commands":[]},{"name":"watch","about":"Print each move of workspaces on a server as it comes, until stopped: of the one the working copy follows if none is named","options":[],"arguments":[{"name":"NAME","required":false,"repeats":true,"help":"The workspaces, at most 64"}],"commands":[]},{"name":"delete","about":"Delete a workspace: `urd ws undelete` brings it back, with its work, for the days the server keeps it in its trash","options":[],"arguments":[{"name":"NAME","required":true,"repeats":false,"help":"The workspace"}],"commands":[]},{"name":"undelete","about":"Bring back a workspace deleted, or dropped at its expiry, while it is in the trash","options":[],"arguments":[{"name":"NAME","required":true,"repeats":false,"help":"The workspace"}],"commands":[]},{"name":"set-expiry","about":"Set when a workspace is dropped, from now: `never` for never","options":[],"arguments":[{"name":"NAME","required":true,"repeats":false,"help":"The workspace"},{"name":"SPAN","required":true,"repeats":false,"help":"How long from now, as `30d`, in minutes (m), hours (h), days (d) or weeks (w); or `never`"}],"commands":[]}]}"#;

const SWITCH_NODE: &str = r#"{"name":"switch","about":"Follow another workspace, or a ref, with the files of its head","options":[{"long":"ref","short":null,"value":"NAME","required":false,"repeats":false,"global":false,"help":"Follow this ref instead of a workspace"}],"arguments":[{"name":"WORKSPACE","required":false,"repeats":false,"help":"The workspace to follow"}],"commands":[]}"#;

const UNDO_NODE: &str = r#"{"name":"undo","about":"Put the workspace back where it was before its last move, the files with it","options":[],"arguments":[],"commands":[]}"#;

const RESTORE_NODE: &str = r#"{"name":"restore","about":"Put the workspace back to a version of its log, the files with it","options":[],"arguments":[{"name":"VERSION","required":true,"repeats":false,"help":"The version, as `urd ws log` lists it"}],"commands":[]}"#;

const PROMOTE_NODE: &str = r#"{"name":"promote","about":"Move a ref forward to a changeset that descends from its head","options":[],"arguments":[{"name":"REF","required":true,"repeats":false,"help":"The ref"},{"name":"REVISION","required":true,"repeats":false,"help":"The changeset to move it to"}],"commands":[]}"#;

const REVERT_NODE: &str = r#"{"name":"revert","about":"Take back the changes of a changeset by a new one on the workspace, the files with it","options":[{"long":"parent","short":null,"value":"N","required":false,"repeats":false,"global":false,"help":"Of a merge: the parent, counted from 1, its changes are taken against"}],"arguments":[{"name":"REVISION","required":true,"repeats":false,"help":"The changeset to take back"}],"commands":[]}"#;

const GRAFT_NODE: &str = r#"{"name":"graft","about":"Make the changes of a changeset again by a new one on the workspace, the files with it","options":[{"long":"parent","short":null,"value":"N","required":false,"repeats":false,"global":false,"help":"Of a merge: the parent, counted from 1, its changes are taken against"}],"arguments":[{"name":"REVISION","required":true,"repeats":false,"help":"The changeset to apply again"}],"commands":[]}"#;

const COMMIT_FILES_NODE: &str = r#"{"name":"commit-files","about":"Commit files given whole on a workspace, without a working copy","options":[{"long":"url","short":null,"value":"URL","required":false,"repeats":false,"global":false,"help":"The repository's URL, as in `https://host/name`, instead of the working copy's"},{"long":"workspace","short":null,"value":"NAME","required":false,"repeats":false,"global":false,"help":"The workspace, instead of the one the working copy follows: made if it is not there"},{"long":"base","short":null,"value":"REVISION","required":false,"repeats":false,"global":false,"help":"Where a workspace that is not there starts: the head of `main` if none is given"},{"long":"put","short":null,"value":"PATH=FILE","required":false,"repeats":true,"global":false,"help":"Write the bytes of FILE, from the working directory, at PATH, from the top"},{"long":"delete","short":null,"value":"PATH","required":false,"repeats":true,"global":false,"help":"Delete the file at PATH, from the top"},{"long":"copy","short":null,"value":"FROM=TO","required":false,"repeats":true,"global":false,"help":"Copy the file at FROM in the head to TO, both from the top"},{"long":"message","short":"m","value":"MESSAGE","required":true,"repeats":true,"global":false,"help":"The message: each -m is a paragraph"},{"long":"provenance","short":null,"value":"MODEL","required":false,"repeats":false,"global":false,"help":"An agent doing this for the user gives its model, exactly provider,family,version, as acme,large,2.1, each time: declared, not proven. `URD_PROVENANCE` if not given"},{"long":"agent-id","short":null,"value":"ID","required":false,"repeats":false,"global":false,"help":"With a model, the agent's id, which tells two agents of one user apart. `URD_AGENT_ID` if not given"},{"long":"agent-program","short":null,"value":"PROGRAM","required":false,"repeats":false,"global":false,"help":"With a model, the agent's program and its version, as acme-cli/3.1. `URD_AGENT_PROGRAM` if not given"}],"arguments":[],"commands":[]}"#;

const REGION_NODE: &str = r#"{"name":"region","about":"Set, list, show or remove regions, folders only their people read and write, and read their log","options":[],"arguments":[],"commands":[{"name":"set","about":"Make a region over a folder, or set who reads and writes one","options":[{"long":"folder","short":null,"value":"PATH","required":true,"repeats":false,"global":false,"help":"The folder it keeps, a path from the top: a region keeps its folder"},{"long":"read","short":null,"value":"USERS","required":false,"repeats":true,"global":false,"help":"Who reads its files: users, with commas between"},{"long":"write","short":null,"value":"USERS","required":false,"repeats":true,"global":false,"help":"Who writes its files, and reads them: users, with commas between"},{"long":"wait","short":null,"value":null,"required":false,"repeats":false,"global":false,"help":"Wait until the history of its folder is copied into it and the region is active"}],"arguments":[{"name":"ID","required":true,"repeats":false,"help":"The region's id: lowercase letters, digits, `.`, `_` and `-`, from a letter or a digit"}],"commands":[]},{"name":"list","about":"List the regions, each with its folder, its people and its state","options":[],"arguments":[],"commands":[]},{"name":"show","about":"Show a region: its folder, its readers, its writers and its state","options":[],"arguments":[{"name":"ID","required":true,"repeats":false,"help":"The region"}],"commands":[]},{"name":"log","about":"Show the log of the regions, its oldest change first: who changed which, and how","options":[{"long":"after","short":null,"value":"SEQUENCE","required":false,"repeats":false,"global":false,"help":"Show the changes after this one only"},{"long":"limit","short":null,"value":"N","required":false,"repeats":false,"global":false,"help":"Show at most N changes"}],"arguments":[{"name":"ID","required":false,"repeats":false,"help":"Show the changes of this region only"}],"commands":[]},{"name":"remove","about":"Remove a region: the files of its folder become public","options":[],"arguments":[{"name":"ID","required":true,"repeats":false,"help":"The region"}],"commands":[]}]}"#;

const NODE_NODE: &str = r#"{"name":"node","about":"Run the daemon of this machine: one cache of objects for all its working copies","options":[],"arguments":[],"commands":[{"name":"status","about":"Show whether the daemon runs, what its caches take on the disk, and what it mounts","options":[],"arguments":[],"commands":[]}]}"#;

const VERSION_NODE: &str = r#"{"name":"version","about":"Print the version of urd","options":[],"arguments":[],"commands":[]}"#;

const HELP_NODE: &str = concat!(
    r#"{"name":"help","about":"Print the help of urd or of a command; with --json, the commands as data","options":[],"#,
    r#""arguments":[{"name":"COMMAND","required":false,"repeats":true,"help":"The command to tell about"}],"commands":[]}"#,
);

const LAND_NODE: &str = concat!(
    r#"{"name":"land","about":"Land the stack of the workspace onto a ref, rebased onto its head, the files following","options":["#,
    r#"{"long":"onto","short":null,"value":"REF","required":false,"repeats":false,"global":false,"help":"The ref to land onto: the workspace's own if not given, else `main`"},"#,
    r#"{"long":"squash","short":null,"value":null,"required":false,"repeats":false,"global":false,"help":"Land the stack as one changeset of its net changes"},"#,
    r#"{"long":"message","short":"m","value":"MESSAGE","required":false,"repeats":true,"global":false,"help":"The message of the squashed changeset, each -m a paragraph: the stack's messages joined if not given"},"#,
    r#"{"long":"keep-attachments","short":null,"value":null,"required":false,"repeats":false,"global":false,"help":"Keep every attachment of the workspace on the change of the stack's first changeset: its plans alone if not given"},"#,
    r#"{"long":"provenance","short":null,"value":"MODEL","required":false,"repeats":false,"global":false,"help":"An agent doing this for the user gives its model, exactly provider,family,version, as acme,large,2.1, each time: declared, not proven. `URD_PROVENANCE` if not given"},"#,
    r#"{"long":"agent-id","short":null,"value":"ID","required":false,"repeats":false,"global":false,"help":"With a model, the agent's id, which tells two agents of one user apart. `URD_AGENT_ID` if not given"},"#,
    r#"{"long":"agent-program","short":null,"value":"PROGRAM","required":false,"repeats":false,"global":false,"help":"With a model, the agent's program and its version, as acme-cli/3.1. `URD_AGENT_PROGRAM` if not given"}],"#,
    r#""arguments":[],"commands":[]}"#,
);

#[test]
fn help_as_json() {
    let tree = format!(
        "{{\"schema\":\"urd.help.v1\",\"command\":{{\"name\":\"urd\",\"about\":\"Version control for people and for programs\",\"options\":[{GLOBAL_OPTIONS}],\"arguments\":[],\"commands\":[{INIT_NODE},{STATUS_NODE},{COMMIT_NODE},{LOG_NODE},{SHOW_NODE_START}{PATCH_OPTIONS}{SHOW_NODE_END},{DIFF_NODE_START}{PATCH_OPTIONS}{DIFF_NODE_END},{CAT_NODE},{LS_NODE},{REFS_NODE},{REF_NODE},{TAGS_NODE},{ATTEST_NODE},{ATTESTATIONS_NODE},{ATTACH_NODE},{ATTACHMENTS_NODE},{IMPORT_NODE},{EXPORT_NODE},{REMOTE_NODE},{LOGIN_NODE},{LOGOUT_NODE},{KEY_NODE},{PUBLISH_NODE},{CLONE_NODE},{SYNC_NODE},{RESOLVE_NODE},{UNMOUNT_NODE},{REDIRECT_NODE},{WS_NODE},{SWITCH_NODE},{UNDO_NODE},{RESTORE_NODE},{PROMOTE_NODE},{REVERT_NODE},{GRAFT_NODE},{COMMIT_FILES_NODE},{REGION_NODE},{NODE_NODE},{VERSION_NODE},{HELP_NODE},{LAND_NODE}]}}}}\n"
    );
    assert_eq!(run(&["help", "--json"]), answer(&tree));
    assert_eq!(run(&["--json", "--help"]), answer(&tree));
    let version = format!("{{\"schema\":\"urd.help.v1\",\"command\":{VERSION_NODE}}}\n");
    assert_eq!(run(&["help", "version", "--json"]), answer(&version));
    let ls = format!("{{\"schema\":\"urd.help.v1\",\"command\":{LS_NODE}}}\n");
    assert_eq!(run(&["help", "ls", "--json"]), answer(&ls));
    assert_eq!(run(&["version", "--json", "-h"]), answer(&version));
}

/// What a line that fails gives: nothing on standard output, `err` on standard error.
fn failed(err: &str) -> Ran {
    Ran {
        exit: Exit::Error,
        out: String::new(),
        err: err.to_owned(),
    }
}

/// What a line that fails with `--json` gives: the document `json`, and `err`.
fn failed_json(json: &str, err: &str) -> Ran {
    Ran {
        exit: Exit::Error,
        out: format!("{json}\n"),
        err: err.to_owned(),
    }
}

#[test]
fn an_unknown_command() {
    let err = "urd: unrecognized subcommand 'xyzzy'\nhint: `urd help` tells what it accepts\n";
    assert_eq!(run(&["xyzzy"]), failed(err));
    assert_eq!(
        run(&["xyzzy", "--json"]),
        failed_json(
            r#"{"schema":"urd.error.v1","code":"usage","exit":1,"message":"unrecognized subcommand 'xyzzy'","hint":"`urd help` tells what it accepts","details":{"problem":"unknown-command","argument":"xyzzy","value":null,"suggestions":[]}}"#,
            err
        )
    );
    // A suggestion, when one is close.
    let err =
        "urd: unrecognized subcommand 'versin'\nhint: a similar subcommand exists: 'version'\n";
    assert_eq!(
        run(&["--json", "versin"]),
        failed_json(
            r#"{"schema":"urd.error.v1","code":"usage","exit":1,"message":"unrecognized subcommand 'versin'","hint":"a similar subcommand exists: 'version'","details":{"problem":"unknown-command","argument":"versin","value":null,"suggestions":["version"]}}"#,
            err
        )
    );
}

#[test]
fn an_unknown_option() {
    // The hint names the help of the command the line was for.
    let err = "urd: unexpected argument '--bogus' found\nhint: `urd help version` tells what it accepts\n";
    assert_eq!(run(&["version", "--bogus"]), failed(err));
    assert_eq!(
        run(&["version", "--bogus", "--json"]),
        failed_json(
            r#"{"schema":"urd.error.v1","code":"usage","exit":1,"message":"unexpected argument '--bogus' found","hint":"`urd help version` tells what it accepts","details":{"problem":"unknown-argument","argument":"--bogus","value":null,"suggestions":[]}}"#,
            err
        )
    );
    // A tip of the parser, when it has one.
    let err =
        "urd: unexpected argument '--jsno' found\nhint: a similar argument exists: '--json'\n";
    assert_eq!(
        run(&["--jsno", "--json"]),
        failed_json(
            r#"{"schema":"urd.error.v1","code":"usage","exit":1,"message":"unexpected argument '--jsno' found","hint":"a similar argument exists: '--json'","details":{"problem":"unknown-argument","argument":"--jsno","value":null,"suggestions":["--json"]}}"#,
            err
        )
    );
}

#[test]
fn a_backend_is_fuse_or_nfs_and_for_a_virtual_working_copy_alone() {
    let err =
        "urd: invalid value 'zfs' for '--backend <BACKEND>'\nhint: a similar value exists: 'nfs'\n";
    assert_eq!(
        run(&["clone", "https://host/mono", "--backend", "zfs"]),
        failed(err)
    );
    // A materialized working copy is served by no daemon.
    let err = "urd: the argument '--materialized' cannot be used with '--backend <BACKEND>'\nhint: `urd help clone` tells what it accepts\n";
    assert_eq!(
        run(&[
            "clone",
            "https://host/mono",
            "--materialized",
            "--backend",
            "nfs",
            "--json"
        ]),
        failed_json(
            r#"{"schema":"urd.error.v1","code":"usage","exit":1,"message":"the argument '--materialized' cannot be used with '--backend <BACKEND>'","hint":"`urd help clone` tells what it accepts","details":{"problem":"conflict","argument":"--materialized","value":null,"suggestions":[]}}"#,
            err
        )
    );
}

#[test]
fn root_may_enter_a_fuse_mount_alone() {
    let err = "urd: the argument '--allow-root' cannot be used with '--materialized'\nhint: `urd help clone` tells what it accepts\n";
    assert_eq!(
        run(&[
            "clone",
            "https://host/mono",
            "--allow-root",
            "--materialized"
        ]),
        failed(err)
    );
    let err = "urd: the argument '--allow-root' cannot be used with '--backend <BACKEND>'\nhint: `urd help clone` tells what it accepts\n";
    assert_eq!(
        run(&[
            "clone",
            "https://host/mono",
            "--allow-root",
            "--backend",
            "nfs"
        ]),
        failed(err)
    );
}

#[test]
fn a_redirection_is_a_link_or_a_bind() {
    let err = "urd: invalid value 'mount' for '--kind <KIND>'\nhint: `urd help redirect add` tells what it accepts\n";
    assert_eq!(
        run(&["redirect", "add", "target", "--kind", "mount"]),
        failed(err)
    );
}

#[test]
fn a_missing_value() {
    let err = "urd: a value is required for '--repository <DIR>' but none was supplied\nhint: `urd help` tells what it accepts\n";
    assert_eq!(run(&["-R"]), failed(err));
    assert_eq!(
        run(&["--json", "-R"]),
        failed_json(
            r#"{"schema":"urd.error.v1","code":"usage","exit":1,"message":"a value is required for '--repository <DIR>' but none was supplied","hint":"`urd help` tells what it accepts","details":{"problem":"missing-value","argument":"--repository <DIR>","value":null,"suggestions":[]}}"#,
            err
        )
    );
}

#[test]
fn no_command_shows_the_short_help_and_fails() {
    let err = format!("{HELP}\nurd: no command given\nhint: `urd help` lists the commands\n");
    assert_eq!(run(&[]), failed(&err));
    assert_eq!(
        run(&["--json"]),
        failed_json(
            r#"{"schema":"urd.error.v1","code":"usage","exit":1,"message":"no command given","hint":"`urd help` lists the commands","details":{"problem":"missing-command","argument":null,"value":null,"suggestions":[]}}"#,
            &err
        )
    );
}

#[test]
fn help_of_an_unknown_command() {
    let err = "urd: `nonsense` is not a command of `urd`\nhint: `urd help` lists them\n";
    assert_eq!(run(&["help", "nonsense"]), failed(err));
    let err =
        "urd: `deeper` is not a command of `urd version`\nhint: `urd help version` lists them\n";
    assert_eq!(
        run(&["help", "version", "deeper", "--json"]),
        failed_json(
            r#"{"schema":"urd.error.v1","code":"usage","exit":1,"message":"`deeper` is not a command of `urd version`","hint":"`urd help version` lists them","details":{"problem":"unknown-command","argument":"deeper","value":null,"suggestions":[]}}"#,
            err
        )
    );
}

#[test]
fn json_is_looked_for_before_the_double_dash_only() {
    // After `--`, `--json` is an argument: the help of a command named `--json`.
    let ran = run(&["help", "--", "--json"]);
    assert_eq!(ran.exit, Exit::Error);
    assert_eq!(ran.out, "");
    assert!(
        ran.err.starts_with("urd: `--json` is not a command"),
        "{ran:?}"
    );
    // Before it, it counts even when the line does not parse.
    let ran = run(&["--json", "nonsense", "--", "x"]);
    assert!(
        ran.out
            .starts_with(r#"{"schema":"urd.error.v1","code":"usage""#)
    );
    // After it, it does not count on such a line either: the failure is for a person.
    let ran = run(&["nonsense", "--", "--json"]);
    assert_eq!(ran.exit, Exit::Error);
    assert_eq!(ran.out, "", "{ran:?}");
    assert!(ran.err.starts_with("urd: "), "{ran:?}");
}

#[test]
fn every_document_is_one_line() {
    for line in [
        &["help", "--json"][..],
        &["version", "--json"],
        &["--json"],
        &["--json", "nonsense"],
        &["--json", "-R"],
    ] {
        let ran = run(line);
        assert_eq!(ran.out.matches('\n').count(), 1, "{line:?}: {ran:?}");
        assert!(ran.out.ends_with('\n'), "{line:?}");
        let document: serde_json::Value = serde_json::from_str(&ran.out).unwrap();
        assert!(document["schema"].as_str().unwrap().starts_with("urd."));
    }
}

/// Arguments that are not Unicode, as the system may give them.
mod not_unicode {
    use std::ffi::OsString;
    use std::path::Path;

    use super::support::{call, in_sim, run_on, vars};
    use urd_cli::{Call, Exit};

    #[cfg(unix)]
    fn bad() -> OsString {
        use std::os::unix::ffi::OsStringExt;
        OsString::from_vec(vec![b'a', 0xff, b'b'])
    }

    #[cfg(windows)]
    fn bad() -> OsString {
        use std::os::windows::ffi::OsStringExt;
        OsString::from_wide(&[u16::from(b'a'), 0xd800, u16::from(b'b')])
    }

    fn with(args: Vec<OsString>) -> super::Ran {
        in_sim(move |env| async move {
            let call = Call {
                args,
                ..call(&[], Path::new("/"), vars(&[]))
            };
            run_on(env, call).await
        })
    }

    #[test]
    fn a_path_may_be_anything_the_system_gives() {
        let ran = with(vec!["-R".into(), bad(), "version".into()]);
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
    }

    #[test]
    fn any_other_argument_must_be_unicode() {
        let ran = with(vec!["help".into(), bad(), "--json".into()]);
        assert_eq!(ran.exit, Exit::Error, "{ran:?}");
        let document: serde_json::Value = serde_json::from_str(&ran.out).unwrap();
        assert_eq!(document["code"], "usage");
        assert_eq!(document["details"]["problem"], "not-utf8");
    }
}

/// A reader that goes away is not an error; a disk that fails is.
mod closed_pipe {
    use std::io;
    use std::path::Path;

    use super::support::{Failing, call, in_sim, vars};
    use urd_cli::Exit;

    /// Runs `args` with standard output failing after `room` bytes with `kind`.
    fn run_into(args: &[&str], room: usize, kind: io::ErrorKind) -> (Exit, String) {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        in_sim(move |env| async move {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let mut out = Failing {
                room,
                kind,
                taken: Vec::new(),
            };
            let mut err = Vec::new();
            let call = call(&args, Path::new("/"), vars(&[]));
            let exit = urd_cli::run(env, call, &mut out, &mut err).await;
            (exit, String::from_utf8(err).unwrap())
        })
    }

    #[test]
    fn a_closed_pipe_ends_quietly() {
        for room in [0, 1, 40] {
            for line in [&["version"][..], &["help"], &["help", "--json"]] {
                assert_eq!(
                    run_into(line, room, io::ErrorKind::BrokenPipe),
                    (Exit::Ok, String::new()),
                    "{line:?} after {room} bytes"
                );
            }
        }
    }

    #[test]
    fn a_failure_keeps_its_exit_code_when_the_pipe_closes() {
        let (exit, err) = run_into(&["--json", "nonsense"], 0, io::ErrorKind::BrokenPipe);
        assert_eq!(exit, Exit::Error);
        assert!(err.starts_with("urd: unrecognized subcommand"), "{err}");
    }

    #[test]
    fn another_error_of_the_output_is_a_failure() {
        let (exit, err) = run_into(&["help"], 10, io::ErrorKind::StorageFull);
        assert_eq!(exit, Exit::Error);
        assert!(err.starts_with("urd: can't write the answer: "), "{err}");
    }

    #[test]
    fn a_writer_that_takes_everything_is_not_failing() {
        let mut out = Failing {
            room: 100,
            kind: io::ErrorKind::BrokenPipe,
            taken: Vec::new(),
        };
        io::Write::write_all(&mut out, b"fits").unwrap();
        assert_eq!(out.taken, b"fits");
    }
}

#[test]
fn a_failure_never_reaches_standard_output_without_json() {
    for line in [
        &["nonsense"][..],
        &["-R"],
        &[],
        &["help", "nonsense"],
        &["version", "-x"],
    ] {
        let ran = run(line);
        assert_eq!(ran.exit, Exit::Error, "{line:?}");
        assert_eq!(ran.out, "", "{line:?}");
        assert!(ran.err.contains("urd: "), "{line:?}");
    }
}

#[test]
fn the_support_writer_fails_when_full() {
    let mut out = Failing {
        room: 0,
        kind: std::io::ErrorKind::BrokenPipe,
        taken: Vec::new(),
    };
    assert!(std::io::Write::write(&mut out, b"x").is_err());
}
