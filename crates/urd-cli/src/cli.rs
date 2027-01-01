//! The command line: its definition, which `clap` parses, and what a line that does not
//! parse becomes.
//!
//! The definition is the one source of truth: the parser reads it, the help is printed from
//! it, and `urd help --json` describes it, so the three can't disagree.

use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;

use clap::error::{ContextKind, ContextValue, ErrorKind};
use clap::{ArgAction, Args, CommandFactory, Parser, Subcommand};
use urd_engine::{
    Approver, AttachmentKind, AttachmentName, AttestationKind, Counting, RefName, WorkspaceName,
};
use urd_store::RegionId;
use urd_types::agent::ModelPattern;
use urd_types::id::TreeId;
use urd_types::path::RepoPath;

use crate::commands::ws::Expiry;
use crate::failure::{Details, Failure};

/// Version control for people and for programs.
#[derive(Debug, Parser)]
#[command(
    name = "urd",
    disable_help_flag = true,
    disable_version_flag = true,
    disable_help_subcommand = true,
    after_help = TOPICS_HELP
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

/// What the help of `urd` says after its commands: the topics of `urd help`.
const TOPICS_HELP: &str = "\
Topics:
  urd help revisions  How a command names a changeset: @, an id, a ref, a tag, git#ID";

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
    Status(StatusArgs),
    /// Record the changes of the working copy, or of some paths, as a changeset, the new head
    Commit {
        /// The message: each -m is a paragraph; with --amend, the new message, the old one
        /// kept if none is given
        #[arg(
            short = 'm',
            long = "message",
            value_name = "MESSAGE",
            required_unless_present = "amend",
            action = ArgAction::Append
        )]
        messages: Vec<String>,
        /// Fold the changes into the head instead, as a new version of it that keeps its
        /// change id
        #[arg(long)]
        amend: bool,
        /// With --amend, fold them into this changeset of the workspace's stack instead of
        /// the head: a revision, or the start of a change id; the changesets above it are
        /// rebased onto the new version
        #[arg(long, value_name = "REVISION", requires = "amend")]
        into: Option<String>,
        /// With --amend, the ref the stack lands onto, whose changesets are never amended:
        /// `main` if not given, when there is one
        #[arg(long, value_name = "REF", value_parser = ref_name, requires = "amend")]
        onto: Option<RefName>,
        /// Record the changes of these files and folders only, each from the working
        /// directory: every change if none is given
        #[arg(value_name = "PATH")]
        paths: Vec<PathBuf>,
        /// The agent that records it for the user
        #[command(flatten)]
        provenance: ProvenanceArgs,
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
    /// List the refs, each with its changeset and the rules a land onto it keeps
    Refs(RefsArgs),
    /// Show or set the rules of a ref: what a land onto it needs
    Ref(RefArgs),
    /// List the tags, each with its changeset, and who made an annotated one, when and why
    Tags(TagsArgs),
    /// Vouch for a changeset's change, or its tree, as an approval or a pass of CI; or revoke
    /// such an attestation
    #[command(after_help = ATTEST_HELP)]
    Attest(AttestArgs),
    /// List the attestations of a changeset's change and of its tree
    Attestations(AttestationsArgs),
    /// Attach a file, such as a plan, to the working copy's workspace, a change or the
    /// repository; or write one back, list its versions, remove it or redact it
    #[command(after_help = ATTACH_HELP)]
    Attach(AttachArgs),
    /// List the attachments of the working copy's workspace, a change or the repository; or
    /// the log of attachments
    Attachments(AttachmentsArgs),
    /// Import a history from another system, or check an import again
    #[command(after_help = IMPORT_EXAMPLE)]
    Import(ImportArgs),
    /// Write refs and tags, and their history, as a stream that `git fast-import` reads, or
    /// to a repository of git as its own objects
    #[command(after_help = EXPORT_HELP, args_conflicts_with_subcommands = true)]
    Export(ExportArgs),
    /// Name the servers the repository is on: add, remove, change or list its remotes
    Remote(RemoteArgs),
    /// Sign in to a server with an SSH key, or keep a token read on standard input
    Login {
        /// The server: a remote's name, or a URL of a repository on it
        #[arg(value_name = "REMOTE|URL")]
        server: String,
        /// The user to sign in as: the one of the last sign-in at the server if none is given
        #[arg(long, value_name = "NAME")]
        user: Option<String>,
        /// The SSH key that signs: a private key, or a public key the agent holds; else the
        /// key of the last sign-in, the agent's keys, then those of ~/.ssh
        #[arg(long, value_name = "FILE")]
        key: Option<PathBuf>,
        /// Keep a token read on standard input instead of signing in
        #[arg(long, conflicts_with_all = ["user", "key"])]
        token: bool,
    },
    /// Forget the token kept for a server
    Logout {
        /// The server: a remote's name, or a URL of a repository on it
        #[arg(value_name = "REMOTE|URL")]
        server: String,
    },
    /// Add, list or remove the SSH keys a user signs in with, on a server
    Key(KeyArgs),
    /// Send the repository to a server, check it there, then work through the server
    Publish(PublishArgs),
    /// Make a working copy of a repository on a server, in a workspace of its own
    Clone(CloneArgs),
    /// Move the working copy to the head of the workspace or the ref it follows on the server
    Sync(SyncArgs),
    /// Settle the conflicts of the head where they are held, or list them
    Resolve(ResolveArgs),
    /// End a virtual working copy: unmount it, and forget it with what it holds
    Unmount(UnmountArgs),
    /// Serve paths of a virtual working copy, as a build's output, from folders on the local disk
    Redirect(RedirectArgs),
    /// Make, list, show, watch, delete or bring back workspaces, set the ref their work goes
    /// onto or when they expire, and read their logs
    Ws(WsArgs),
    /// Follow another workspace, or a ref, with the files of its head
    Switch(SwitchArgs),
    /// Put the workspace back where it was before its last move, the files with it
    Undo,
    /// Put the workspace back to a version of its log, the files with it
    Restore {
        /// The version, as `urd ws log` lists it
        #[arg(value_name = "VERSION")]
        number: u64,
    },
    /// Move a ref forward to a changeset that descends from its head
    Promote {
        /// The ref
        #[arg(value_name = "REF", value_parser = ref_name)]
        reference: RefName,
        /// The changeset to move it to
        #[arg(value_name = "REVISION")]
        revision: String,
    },
    /// Take back the changes of a changeset by a new one on the workspace, the files with it
    Revert {
        /// The changeset to take back
        #[arg(value_name = "REVISION")]
        revision: String,
        /// Of a merge: the parent, counted from 1, its changes are taken against
        #[arg(long, value_name = "N")]
        parent: Option<u32>,
    },
    /// Make the changes of a changeset again by a new one on the workspace, the files with it
    Graft {
        /// The changeset to apply again
        #[arg(value_name = "REVISION")]
        revision: String,
        /// Of a merge: the parent, counted from 1, its changes are taken against
        #[arg(long, value_name = "N")]
        parent: Option<u32>,
    },
    /// Commit files given whole on a workspace, without a working copy
    CommitFiles(CommitFilesArgs),
    /// Set, list, show or remove regions, folders only their people read and write, and read
    /// their log
    #[command(after_help = REGION_HELP)]
    Region(RegionArgs),
    /// Run the daemon of this machine: one cache of objects for all its working copies
    #[command(after_help = NODE_HELP)]
    Node(NodeArgs),
    /// Print the version of urd
    Version,
    /// Print the help of urd or of a command; with --json, the commands as data
    Help {
        /// The command to tell about
        #[arg(value_name = "COMMAND")]
        command: Vec<String>,
    },
    /// Land the stack of the workspace onto a ref, rebased onto its head, the files following
    Land(LandArgs),
}

/// What the help of `urd node` says after its options.
const NODE_HELP: &str = "\
The daemon serves the user who runs it, on a free port of the loopback, from the folder
named by URD_NODE_DIR, else urd/node in the user's folder of caches: $XDG_CACHE_HOME or
$HOME/.cache on Linux, $HOME/Library/Caches on macOS, %LOCALAPPDATA% on Windows. Commands
find it there, and read and fetch through it; with URD_NODE=off, or without a daemon,
they go to the server. Its cache can be deleted while it is stopped.

Its caches take at most 10 GiB on the disk, or the size URD_NODE_CACHE_LIMIT says, else
node.cache-limit in the user's configuration: bytes, or a number and a unit, \"20 GiB\".
The files virtual working copies read count too. Past it, the daemon removes what was
used least lately: caches of repositories, whole, and files read, but never a file open,
nor the changes of a working copy; it fetches again what is asked of them. `urd node
status` shows what they take, and the working copies it mounts: why one is not mounted,
and when it tries again.

To keep it running, as a user service of systemd, in ~/.config/systemd/user/urd-node.service:
  [Unit]
  Description=urd node
  [Service]
  ExecStart=/usr/local/bin/urd node
  Restart=on-failure
  [Install]
  WantedBy=default.target
then `systemctl --user enable --now urd-node`.

As an agent of launchd, in ~/Library/LaunchAgents/urd.node.plist:
  <?xml version=\"1.0\" encoding=\"UTF-8\"?>
  <plist version=\"1.0\"><dict>
    <key>Label</key><string>urd.node</string>
    <key>ProgramArguments</key><array><string>/usr/local/bin/urd</string><string>node</string></array>
    <key>RunAtLoad</key><true/>
    <key>KeepAlive</key><true/>
  </dict></plist>
then `launchctl load ~/Library/LaunchAgents/urd.node.plist`.";

/// The arguments of `urd node`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Args)]
pub struct NodeArgs {
    /// What to do instead of running the daemon
    #[command(subcommand)]
    pub command: Option<NodeCommand>,
}

/// The commands of `urd node`.
#[derive(Clone, Debug, PartialEq, Eq, Subcommand)]
pub enum NodeCommand {
    /// Show whether the daemon runs, what its caches take on the disk, and what it mounts
    Status,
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
    /// Show the versions of its change instead, oldest first: the commit, each amend, each
    /// rebase and the land, each with the version it came from
    #[arg(long, conflicts_with_all = ["after", "context"])]
    pub versions: bool,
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

/// The arguments of `urd refs`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Args)]
pub struct RefsArgs {
    /// List the refs after this name only
    #[arg(long, value_name = "NAME", value_parser = ref_name)]
    pub after: Option<RefName>,
    /// List at most N refs
    #[arg(long, value_name = "N", value_parser = limit)]
    pub limit: Option<usize>,
}

/// The arguments of `urd ref`.
#[derive(Debug, Args)]
pub struct RefArgs {
    /// What to do with the ref
    #[command(subcommand)]
    pub command: RefCommand,
}

/// The commands of `urd ref`.
#[derive(Debug, Subcommand)]
pub enum RefCommand {
    /// Show the rules a land onto a ref keeps, or set them: with no option, show them
    #[command(after_help = REF_RULES_HELP)]
    Rules(RefRulesArgs),
}

/// What the help of `urd ref rules` says after its options.
const REF_RULES_HELP: &str = "\
A ref with rules moves only by `urd land`, which checks them inside the round that moves
it. --tested: the tree the ref would move to needs an attestation of the kind (ci if no
--ci-kind) by one of the users --ci-by names, so CI attests the tree a refused land names,
then the same land lands. --approvals N: each changeset of the stack that changes a path
under an --approval-path (any path if none) needs N attestations of the kind (approval if
no --approval-kind) of its change, by users who write the repository, among the
--approver users if given, and no file is merged on the server. --strict: a file both the
stack and the ref changed is refused, never merged. --squash: lands must be squashed.
--no-... turns a rule off; options not given leave their rule as it is.

The approvals of a changeset's own people count: its author, the owner of its workspace
and its lander, with their agents. --self-refused refuses them, as every rule of approvals
did before this option: a rule set then counts them now, until it is set again with it.
--approve-by says whose approvals count, the person's, an agent's or either, for everyone
or as USER=WHO for one user, whose entry wins; --approve-model the models an agent's
approval must be of (provider,family,version, a + after it for that version or a later
one of the same provider and family), for everyone or as USER=MODEL. Approvals count once
per identity: the person, and each agent by its model and id, an agent without an id
once; --approval-counting per-person counts each user once, whoever of them approved.

On a server, the rules are set with a token that administers the repository. Each change
is logged with who made it, when, and the rules before and after.

Examples:
  urd ref rules main
  urd ref rules main --tested --ci-by ci-bot --approvals 1 --approval-path src
  urd ref rules main --approvals 2 --approve-by agent --approve-model acme,large,2.1+
  urd ref rules main --self-refused --approve-by bob=person
  urd ref rules main --no-approvals --squash";

/// The arguments of `urd ref rules`: the ref, and the rules to change.
#[derive(Clone, Debug, PartialEq, Eq, Args)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "one flag a rule, and one to turn it off"
)]
pub struct RefRulesArgs {
    /// The ref
    #[arg(value_name = "REF", value_parser = ref_name)]
    pub reference: RefName,
    /// Lands need an attestation of the tree the ref moves to
    #[arg(long, conflicts_with = "no_tested")]
    pub tested: bool,
    /// The kind of attestation of the tree that --tested needs: ci if absent
    #[arg(
        long,
        value_name = "KIND",
        value_parser = attestation_kind,
        conflicts_with = "no_tested"
    )]
    pub ci_kind: Option<AttestationKind>,
    /// A user whose attestations of the tree count for --tested; given again, the users add
    /// up, and replace those set before
    #[arg(
        long,
        value_name = "USER",
        value_parser = user_name,
        action = ArgAction::Append,
        conflicts_with = "no_tested"
    )]
    pub ci_by: Vec<String>,
    /// Lands need no attestation of a tree
    #[arg(long)]
    pub no_tested: bool,
    /// Each changeset that changes a covered path needs N approvals by users who write the
    /// repository
    #[arg(
        long,
        value_name = "N",
        value_parser = clap::value_parser!(u32).range(1..=i64::from(urd_engine::MAX_APPROVALS)),
        conflicts_with = "no_approvals"
    )]
    pub approvals: Option<u32>,
    /// The kind of attestation that counts as an approval: approval if absent
    #[arg(
        long,
        value_name = "KIND",
        value_parser = attestation_kind,
        conflicts_with = "no_approvals"
    )]
    pub approval_kind: Option<AttestationKind>,
    /// Only changesets that change a path under this one need approvals; given again, the
    /// paths add up, and replace those set before
    #[arg(
        long,
        value_name = "PATH",
        value_parser = repo_path,
        action = ArgAction::Append,
        conflicts_with = "no_approvals"
    )]
    pub approval_path: Vec<RepoPath>,
    /// Only this user's approvals count; given again, the users add up, and replace those
    /// set before
    #[arg(
        long,
        value_name = "USER",
        value_parser = user_name,
        action = ArgAction::Append,
        conflicts_with = "no_approvals"
    )]
    pub approver: Vec<String>,
    /// Lands need no approvals
    #[arg(long)]
    pub no_approvals: bool,
    /// The approvals of a changeset's own people (its author, its workspace's owner, its
    /// lander, their agents) do not count
    #[arg(long, conflicts_with_all = ["no_self_refused", "no_approvals"])]
    pub self_refused: bool,
    /// The approvals of a changeset's own people count: the default
    #[arg(long, conflicts_with = "no_approvals")]
    pub no_self_refused: bool,
    /// Whose approvals count: person, agent or either, for everyone, or USER=WHO for one
    /// user; given again, the entries add up, and with --approve-model replace those set
    /// before
    #[arg(
        long,
        value_name = "[USER=]WHO",
        value_parser = approve_by,
        action = ArgAction::Append,
        conflicts_with_all = ["no_approve_by", "no_approvals"]
    )]
    pub approve_by: Vec<(Option<String>, Approver)>,
    /// A model whose agents' approvals count, provider,family,version, a + after it for
    /// that version or a later one: for everyone, or USER=MODEL for one user; given again,
    /// the models add up
    #[arg(
        long,
        value_name = "[USER=]MODEL",
        value_parser = approve_model,
        action = ArgAction::Append,
        conflicts_with_all = ["no_approve_by", "no_approvals"]
    )]
    pub approve_model: Vec<(Option<String>, ModelPattern)>,
    /// Anyone who writes approves, the person or an agent of any model: the default
    #[arg(long, conflicts_with = "no_approvals")]
    pub no_approve_by: bool,
    /// How approvals count: per-identity (the person and each agent once; the default) or
    /// per-person (each user once)
    #[arg(
        long,
        value_name = "HOW",
        value_parser = counting,
        conflicts_with = "no_approvals"
    )]
    pub approval_counting: Option<Counting>,
    /// A file both the stack and the ref changed is refused, never merged
    #[arg(long, conflicts_with = "no_strict")]
    pub strict: bool,
    /// Files both sides changed may be merged on the server again
    #[arg(long)]
    pub no_strict: bool,
    /// Lands must be squashed
    #[arg(long, conflicts_with = "no_squash")]
    pub squash: bool,
    /// Lands need not be squashed
    #[arg(long)]
    pub no_squash: bool,
}

impl RefRulesArgs {
    /// Whether the line changes who approves, or how approvals count.
    pub fn touches_who(&self) -> bool {
        self.self_refused
            || self.no_self_refused
            || !self.approve_by.is_empty()
            || !self.approve_model.is_empty()
            || self.no_approve_by
            || self.approval_counting.is_some()
    }

    /// Whether the line changes any rule: if not, the command shows them.
    pub fn changes(&self) -> bool {
        self.tested
            || self.ci_kind.is_some()
            || !self.ci_by.is_empty()
            || self.no_tested
            || self.approvals.is_some()
            || self.approval_kind.is_some()
            || !self.approval_path.is_empty()
            || !self.approver.is_empty()
            || self.no_approvals
            || self.touches_who()
            || self.strict
            || self.no_strict
            || self.squash
            || self.no_squash
    }
}

/// The arguments of `urd tags`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Args)]
pub struct TagsArgs {
    /// List the tags after this name only
    #[arg(long, value_name = "NAME", value_parser = ref_name)]
    pub after: Option<RefName>,
    /// List at most N tags
    #[arg(long, value_name = "N", value_parser = limit)]
    pub limit: Option<usize>,
}

/// The examples of `urd import`.
const IMPORT_EXAMPLE: &str = "Examples:
  urd import git ../project
  urd import verify git ../project
  hg-fast-export | urd import stream --source hg";

/// The arguments of `urd remote`.
#[derive(Debug, Args)]
pub struct RemoteArgs {
    /// What to do with the remotes
    #[command(subcommand)]
    pub command: RemoteCommand,
}

/// The commands of `urd remote`.
#[derive(Debug, Subcommand)]
pub enum RemoteCommand {
    /// Name a repository on a server: its base URL, as in `https://host/name`
    Add {
        /// The remote's name: letters, digits, `-` and `_`
        #[arg(value_name = "NAME")]
        name: String,
        /// The repository's URL
        #[arg(value_name = "URL")]
        url: String,
    },
    /// Forget a remote
    Remove {
        /// The remote's name
        #[arg(value_name = "NAME")]
        name: String,
    },
    /// Give a remote a new URL, as when its repository moved to a new name on its server
    SetUrl {
        /// The remote's name
        #[arg(value_name = "NAME")]
        name: String,
        /// The repository's new URL
        #[arg(value_name = "URL")]
        url: String,
    },
    /// List the remotes, and which is the repository's server
    List,
}

/// The arguments of `urd key`.
#[derive(Debug, Args)]
pub struct KeyArgs {
    /// What to do with the keys
    #[command(subcommand)]
    pub command: KeyCommand,
}

/// The commands of `urd key`.
#[derive(Debug, Subcommand)]
pub enum KeyCommand {
    /// Add a key to the user of the last sign-in, with the proof of a key it holds; or to
    /// another user, with a token that manages it
    Add {
        /// The server: a remote's name, or a URL of a repository on it
        #[arg(value_name = "REMOTE|URL")]
        server: String,
        /// The key: its public key, or its private key with the public key beside it
        #[arg(value_name = "FILE")]
        file: PathBuf,
        /// The user to add it to, with a token that manages the user: no proof is made
        #[arg(long, value_name = "NAME")]
        user: Option<String>,
        /// The key that proves the user holds one already: the key of the last sign-in if
        /// none is given
        #[arg(long, value_name = "FILE", conflicts_with = "user")]
        key: Option<PathBuf>,
    },
    /// List the keys of the user of the token, or of another user
    List {
        /// The server: a remote's name, or a URL of a repository on it
        #[arg(value_name = "REMOTE|URL")]
        server: String,
        /// The user, with a token that may see it
        #[arg(long, value_name = "NAME")]
        user: Option<String>,
    },
    /// Remove a key of the user of the last sign-in, a lost one say, with the proof of
    /// another; or of another user, with a token that manages it
    Remove {
        /// The server: a remote's name, or a URL of a repository on it
        #[arg(value_name = "REMOTE|URL")]
        server: String,
        /// The key's fingerprint, as `urd key list` and `ssh-keygen -l` print it
        #[arg(value_name = "FINGERPRINT")]
        fingerprint: String,
        /// The user to remove it from, with a token that manages the user: no proof is made
        #[arg(long, value_name = "NAME")]
        user: Option<String>,
        /// Another key of the user that proves it is the user's, and reaches at least as far:
        /// the key of the last sign-in if none is given
        #[arg(long, value_name = "FILE", conflicts_with = "user")]
        key: Option<PathBuf>,
    },
}

/// The arguments of `urd publish`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Args)]
pub struct PublishArgs {
    /// The remote to publish to: the only one if none is named
    #[arg(value_name = "REMOTE")]
    pub remote: Option<String>,
    /// Follow this ref on the server instead of a workspace, made at the head if the
    /// repository has no ref of that name
    #[arg(long = "ref", value_name = "NAME", conflicts_with = "workspace")]
    pub reference: Option<String>,
    /// Follow this workspace on the server, made at the head if it is not there, instead of
    /// one of the user's own
    #[arg(long, value_name = "NAME", value_parser = workspace_name)]
    pub workspace: Option<WorkspaceName>,
}

/// The arguments of `urd clone`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Args)]
pub struct CloneArgs {
    /// Write the files of the head in the working copy, instead of a virtual working copy
    /// that the machine's daemon mounts, its files fetched as they are read (Linux)
    #[arg(long)]
    pub materialized: bool,
    /// The repository's URL, as in `https://host/name`
    #[arg(value_name = "URL")]
    pub url: String,
    /// The top of the working copy: the last name of the URL if none is given
    #[arg(value_name = "DIR")]
    pub dir: Option<PathBuf>,
    /// Follow this ref instead of a workspace
    #[arg(long = "ref", value_name = "NAME", conflicts_with = "workspace")]
    pub reference: Option<String>,
    /// Follow this workspace, which must be there, instead of one of the user's own made
    /// at the head of `main`
    #[arg(long, value_name = "NAME", value_parser = workspace_name)]
    pub workspace: Option<WorkspaceName>,
    /// How the daemon serves the virtual working copy: `fuse`, the default, or `nfs`
    /// (NFS version 3 on the loopback, which mounting takes root for)
    #[arg(long, value_name = "BACKEND", value_parser = ["fuse", "nfs"], conflicts_with = "materialized")]
    pub backend: Option<String>,
    /// Let root enter the mount, as a container runtime run as root needs: Urd's privileged
    /// helper makes it, if its administrator allows it; every other user is refused
    #[arg(long, conflicts_with_all = ["materialized", "backend"])]
    pub allow_root: bool,
}

/// The arguments of `urd commit-files`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Args)]
pub struct CommitFilesArgs {
    /// The repository's URL, as in `https://host/name`, instead of the working copy's
    #[arg(long, value_name = "URL", requires = "workspace")]
    pub url: Option<String>,
    /// The workspace, instead of the one the working copy follows: made if it is not there
    #[arg(long, value_name = "NAME", value_parser = workspace_name)]
    pub workspace: Option<WorkspaceName>,
    /// Where a workspace that is not there starts: the head of `main` if none is given
    #[arg(long, value_name = "REVISION")]
    pub base: Option<String>,
    /// Write the bytes of FILE, from the working directory, at PATH, from the top
    #[arg(long, value_name = "PATH=FILE")]
    pub put: Vec<String>,
    /// Delete the file at PATH, from the top
    #[arg(long, value_name = "PATH")]
    pub delete: Vec<String>,
    /// Copy the file at FROM in the head to TO, both from the top
    #[arg(long, value_name = "FROM=TO")]
    pub copy: Vec<String>,
    /// The message: each -m is a paragraph
    #[arg(
        short = 'm',
        long = "message",
        value_name = "MESSAGE",
        required = true,
        action = ArgAction::Append
    )]
    pub messages: Vec<String>,
    /// The agent that commits for the user
    #[command(flatten)]
    pub provenance: ProvenanceArgs,
}

/// The arguments of `urd sync`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Args)]
pub struct SyncArgs {
    /// In a working copy that follows a workspace, the ref the server rebases its stack onto
    /// when the ref moved past its base: the workspace's own if not given, else `main`
    #[arg(long, value_name = "REF", value_parser = ref_name)]
    pub onto: Option<RefName>,
}

/// The arguments of `urd status`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Args)]
pub struct StatusArgs {
    /// Only the files that changed since the status that gave TOKEN (a virtual working copy)
    #[arg(long, value_name = "TOKEN")]
    pub since: Option<String>,
}

/// The arguments of `urd unmount`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Args)]
pub struct UnmountArgs {
    /// The top of the virtual working copy: the one the working directory is in if none is
    /// given
    #[arg(value_name = "DIR")]
    pub dir: Option<PathBuf>,
    /// Forget its changes too: else a working copy with changes is not unmounted
    #[arg(long)]
    pub discard: bool,
}

/// The arguments of `urd redirect`.
#[derive(Debug, Args)]
pub struct RedirectArgs {
    /// What to do with the redirections
    #[command(subcommand)]
    pub command: RedirectCommand,
}

/// The commands of `urd redirect`.
#[derive(Debug, Subcommand)]
pub enum RedirectCommand {
    /// Show a path as a link to a folder on the local disk: nothing under it is a change
    Add {
        /// The path, from the working directory: one the working copy holds nothing at
        #[arg(value_name = "PATH")]
        path: PathBuf,
        /// How the mount shows it: `link`, the default, or `bind`, an ordinary folder on
        /// which Urd's privileged helper binds the folder (a link where there is none)
        #[arg(long, value_name = "KIND", value_parser = ["link", "bind"])]
        kind: Option<String>,
    },
    /// Show a path as the working copy holds it again
    Remove {
        /// The path, from the working directory
        #[arg(value_name = "PATH")]
        path: PathBuf,
        /// Remove its folder too, with what it holds: else it is kept
        #[arg(long)]
        discard: bool,
    },
    /// List the redirected paths, each with its folder
    List,
}

/// The arguments of `urd ws`.
#[derive(Debug, Args)]
pub struct WsArgs {
    /// What to do with the workspaces
    #[command(subcommand)]
    pub command: WsCommand,
}

/// The commands of `urd ws`.
#[derive(Debug, Subcommand)]
pub enum WsCommand {
    /// Make a workspace, the user's own, at a changeset: @ if none is given
    New {
        /// The workspace's name: lowercase letters, digits, `.`, `_` and `-`
        #[arg(value_name = "NAME", value_parser = workspace_name)]
        name: WorkspaceName,
        /// The changeset it starts at: a ref named here is the one its work goes onto
        #[arg(long, value_name = "REVISION", default_value = "@")]
        from: String,
        /// The ref its work goes onto, which `urd sync` and `urd land` take when not given
        /// one: the ref `--from` names if not given
        #[arg(long, value_name = "REF", value_parser = ref_name)]
        onto: Option<RefName>,
        /// Drop it once this long has passed, as `30d`: in minutes (m), hours (h), days (d)
        /// or weeks (w). It never expires if not given
        #[arg(long, value_name = "SPAN", value_parser = lifetime)]
        expires: Option<Duration>,
    },
    /// List the workspaces, each with its owner, its head, its size and its last use
    List {
        /// List the user's own only
        #[arg(long)]
        mine: bool,
        /// List those whose head has not moved for this long only, as `30d`
        #[arg(long, value_name = "SPAN", value_parser = span)]
        unused_for: Option<Duration>,
        /// List the workspaces after this name only
        #[arg(long, value_name = "NAME", value_parser = workspace_name)]
        after: Option<WorkspaceName>,
        /// List at most N workspaces
        #[arg(long, value_name = "N", value_parser = limit)]
        limit: Option<usize>,
    },
    /// Show a workspace: the one the working copy follows if none is named
    Show {
        /// The workspace
        #[arg(value_name = "NAME", value_parser = workspace_name)]
        name: Option<WorkspaceName>,
    },
    /// Set the ref a workspace's work goes onto, which `urd sync` and `urd land` take when
    /// not given one
    SetOnto {
        /// The workspace
        #[arg(value_name = "NAME", value_parser = workspace_name)]
        name: WorkspaceName,
        /// The ref, which the repository must have
        #[arg(value_name = "REF", value_parser = ref_name)]
        reference: RefName,
    },
    /// Show the log of a workspace, its newest version first: every move of its head
    Log {
        /// The workspace: the one the working copy follows if none is named
        #[arg(value_name = "NAME", value_parser = workspace_name)]
        name: Option<WorkspaceName>,
        /// Show the versions before this one only
        #[arg(long, value_name = "VERSION")]
        before: Option<u64>,
        /// Show at most N versions
        #[arg(long, value_name = "N", value_parser = limit)]
        limit: Option<usize>,
    },
    /// Print each move of workspaces on a server as it comes, until stopped: of the one the
    /// working copy follows if none is named
    Watch {
        /// The workspaces, at most 64
        #[arg(value_name = "NAME", value_parser = workspace_name)]
        names: Vec<WorkspaceName>,
    },
    /// Delete a workspace: `urd ws undelete` brings it back, with its work, for the days
    /// the server keeps it in its trash
    Delete {
        /// The workspace
        #[arg(value_name = "NAME", value_parser = workspace_name)]
        name: WorkspaceName,
    },
    /// Bring back a workspace deleted, or dropped at its expiry, while it is in the trash
    Undelete {
        /// The workspace
        #[arg(value_name = "NAME", value_parser = workspace_name)]
        name: WorkspaceName,
    },
    /// Set when a workspace is dropped, from now: `never` for never
    SetExpiry {
        /// The workspace
        #[arg(value_name = "NAME", value_parser = workspace_name)]
        name: WorkspaceName,
        /// How long from now, as `30d`, in minutes (m), hours (h), days (d) or weeks (w); or
        /// `never`
        #[arg(value_name = "SPAN", value_parser = expiry)]
        expiry: Expiry,
    },
}

/// What the help of `urd region` says after its commands.
const REGION_HELP: &str = "\
A region is a folder of a repository on a server whose files only its readers read and
only its writers write; a writer is a reader too. A region inside another is read and
written by the people of both. Its record names users as the server's tokens do, and a
token that administers the repository has no access to a region its user is not in. Only
such a token sets or removes a region; any token lists, shows and logs them.

A region made over a folder with files in the history copies them, every past version, into
its namespace on the server, then withdraws the public copies that no file outside a region
holds: it is copying until then, and active after; `--wait` waits for it. What a client or
another server fetched before stays with them. Removed, its files are public, past
versions included.";

/// The arguments of `urd region`.
#[derive(Debug, Args)]
pub struct RegionArgs {
    /// What to do with the regions
    #[command(subcommand)]
    pub command: RegionCommand,
}

/// The commands of `urd region`.
#[derive(Debug, Subcommand)]
pub enum RegionCommand {
    /// Make a region over a folder, or set who reads and writes one
    Set {
        /// The region's id: lowercase letters, digits, `.`, `_` and `-`, from a letter or a
        /// digit
        #[arg(value_name = "ID", value_parser = region_id)]
        id: RegionId,
        /// The folder it keeps, a path from the top: a region keeps its folder
        #[arg(long, value_name = "PATH", value_parser = repo_path)]
        folder: RepoPath,
        /// Who reads its files: users, with commas between
        #[arg(long = "read", value_name = "USERS", value_delimiter = ',', action = ArgAction::Append)]
        readers: Vec<String>,
        /// Who writes its files, and reads them: users, with commas between
        #[arg(long = "write", value_name = "USERS", value_delimiter = ',', action = ArgAction::Append)]
        writers: Vec<String>,
        /// Wait until the history of its folder is copied into it and the region is active
        #[arg(long)]
        wait: bool,
    },
    /// List the regions, each with its folder, its people and its state
    List,
    /// Show a region: its folder, its readers, its writers and its state
    Show {
        /// The region
        #[arg(value_name = "ID", value_parser = region_id)]
        id: RegionId,
    },
    /// Show the log of the regions, its oldest change first: who changed which, and how
    Log {
        /// Show the changes of this region only
        #[arg(value_name = "ID", value_parser = region_id)]
        id: Option<RegionId>,
        /// Show the changes after this one only
        #[arg(long, value_name = "SEQUENCE")]
        after: Option<u64>,
        /// Show at most N changes
        #[arg(long, value_name = "N", value_parser = limit)]
        limit: Option<usize>,
    },
    /// Remove a region: the files of its folder become public
    Remove {
        /// The region
        #[arg(value_name = "ID", value_parser = region_id)]
        id: RegionId,
    },
}

/// The arguments of `urd switch`.
#[derive(Clone, Debug, PartialEq, Eq, Args)]
pub struct SwitchArgs {
    /// The workspace to follow
    #[arg(
        value_name = "WORKSPACE",
        value_parser = workspace_name,
        required_unless_present = "reference",
        conflicts_with = "reference"
    )]
    pub workspace: Option<WorkspaceName>,
    /// Follow this ref instead of a workspace
    #[arg(long = "ref", value_name = "NAME", value_parser = ref_name)]
    pub reference: Option<RefName>,
}

/// The arguments of `urd resolve`.
#[derive(Clone, Debug, PartialEq, Eq, Args)]
pub struct ResolveArgs {
    /// The conflicted paths to settle, or a side file of one, each from the working
    /// directory: every conflicted path if none is given
    #[arg(value_name = "PATH")]
    pub paths: Vec<PathBuf>,
    /// Settle each with that side's file instead of the working copy's
    #[arg(long, value_name = "SIDE", value_parser = ["ours", "theirs", "base"], conflicts_with = "list")]
    pub take: Option<String>,
    /// Take a file that still holds markers, or a conflict whose side files are still there,
    /// as it stands
    #[arg(long, conflicts_with = "list")]
    pub force: bool,
    /// List the conflicts left instead, with why the other side changed them
    #[arg(long, conflicts_with = "paths")]
    pub list: bool,
}

/// The arguments of `urd land`.
#[derive(Clone, Debug, PartialEq, Eq, Args)]
pub struct LandArgs {
    /// The ref to land onto: the workspace's own if not given, else `main`
    #[arg(long, value_name = "REF", value_parser = ref_name)]
    pub onto: Option<RefName>,
    /// Land the stack as one changeset of its net changes
    #[arg(long)]
    pub squash: bool,
    /// The message of the squashed changeset, each -m a paragraph: the stack's messages
    /// joined if not given
    #[arg(
        short = 'm',
        long = "message",
        value_name = "MESSAGE",
        requires = "squash",
        action = ArgAction::Append
    )]
    pub messages: Vec<String>,
    /// Keep every attachment of the workspace on the change of the stack's first changeset:
    /// its plans alone if not given
    #[arg(long)]
    pub keep_attachments: bool,
    /// The agent that lands it for the user: the ref's log names it; the changesets landed
    /// keep their own provenance
    #[command(flatten)]
    pub provenance: ProvenanceArgs,
}

/// Who does a command's work beside the user: an agent working for them, with their token.
#[derive(Clone, Debug, Default, PartialEq, Eq, Args)]
pub struct ProvenanceArgs {
    /// An agent doing this for the user gives its model, exactly provider,family,version, as
    /// acme,large,2.1, each time: declared, not proven. `URD_PROVENANCE` if not given
    #[arg(long, value_name = "MODEL")]
    pub provenance: Option<String>,
    /// With a model, the agent's id, which tells two agents of one user apart.
    /// `URD_AGENT_ID` if not given
    #[arg(long, value_name = "ID")]
    pub agent_id: Option<String>,
    /// With a model, the agent's program and its version, as acme-cli/3.1.
    /// `URD_AGENT_PROGRAM` if not given
    #[arg(long, value_name = "PROGRAM")]
    pub agent_program: Option<String>,
}

/// The arguments of `urd import`.
#[derive(Debug, Args)]
pub struct ImportArgs {
    /// What to import from
    #[command(subcommand)]
    pub command: ImportCommand,
}

/// The commands of `urd import`.
#[derive(Debug, Subcommand)]
pub enum ImportCommand {
    /// Import the branches and tags of a repository of git, and their history
    #[command(after_help = IMPORT_GIT_HELP)]
    Git(ImportGitArgs),
    /// Import the history a `fast-import` stream holds, from git or any other system
    #[command(after_help = IMPORT_STREAM_HELP)]
    Stream(ImportStreamArgs),
    /// Check an import again
    #[command(after_help = VERIFY_EXAMPLE)]
    Verify(VerifyArgs),
}

/// What the help of `urd import git` says after its options.
const IMPORT_GIT_HELP: &str = "\
Each commit becomes a changeset, checked by the id of its tree before it is recorded. A
branch becomes a ref of the same name (the branch HEAD names becomes `main`), and a tag a
tag; what has no name Urd can take is listed, with how to name it. Refs move forward only.

A run stopped anywhere, by a signal, a crash or a power cut, says nothing more: the same
command run again goes on from where it stopped, and run later, imports what is new.

Examples:
  urd import git ../project
  urd import git ../project --ref master=main --ref Feature=feature --no-tags";

/// The arguments of `urd import git`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Args)]
pub struct ImportGitArgs {
    /// The repository of git: the top of its working directory, or a bare repository
    #[arg(value_name = "PATH")]
    pub path: PathBuf,
    /// Import this branch (its name after `refs/heads/`), as NAME if given; given once or
    /// more, only the branches given
    #[arg(long = "ref", value_name = "BRANCH[=NAME]", action = ArgAction::Append)]
    pub refs: Vec<OsString>,
    /// Import this tag (its name after `refs/tags/`), as NAME if given; given once or more,
    /// only the tags given
    #[arg(long = "tag", value_name = "TAG[=NAME]", action = ArgAction::Append)]
    pub tags: Vec<OsString>,
    /// Import no tag
    #[arg(long, conflicts_with = "tags")]
    pub no_tags: bool,
    /// The name of the source, under which the import keeps which commit became which
    /// changeset
    #[arg(long, value_name = "NAME", default_value = "git")]
    pub source: String,
    /// How many processes of git read the repository at once
    #[arg(long, value_name = "N", value_parser = readers, default_value_t = urd_import::pipeline::DEFAULT_READERS)]
    pub readers: usize,
}

/// What the help of `urd import stream` says after its options.
const IMPORT_STREAM_HELP: &str = "\
Each commit becomes a changeset, and its `original-oid`, if the stream gives one, is mapped to it
under the source. A branch becomes a ref of the same name, and a tag a tag; what has no name Urd
can take is listed, with how to name it. Refs move forward only, and come last.

A stream refused names its line and its command. A run stopped anywhere leaves what it made
durable, and the same stream given again goes on from there. --export-marks writes the marks the
stream set, with Urd's ids, for --import-marks of the next stream to continue it.

Examples:
  git fast-export --all --show-original-ids --signed-tags=verbatim | urd import stream --source git
  urd import stream --source hg --export-marks hg.marks hg.stream
  urd import stream --source hg --import-marks hg.marks --export-marks hg.marks more.stream";

/// The arguments of `urd import stream`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Args)]
pub struct ImportStreamArgs {
    /// The stream; standard input if none is given
    #[arg(value_name = "FILE")]
    pub file: Option<PathBuf>,
    /// The name of the source, under which the import keeps which commit became which
    /// changeset
    #[arg(long, value_name = "NAME", required = true)]
    pub source: String,
    /// Import this branch (its name after `refs/heads/`), as NAME if given; given once or
    /// more, only the branches given
    #[arg(long = "ref", value_name = "BRANCH[=NAME]", action = ArgAction::Append)]
    pub refs: Vec<OsString>,
    /// Import this tag (its name after `refs/tags/`), as NAME if given; given once or more,
    /// only the tags given
    #[arg(long = "tag", value_name = "TAG[=NAME]", action = ArgAction::Append)]
    pub tags: Vec<OsString>,
    /// Import no tag
    #[arg(long, conflicts_with = "tags")]
    pub no_tags: bool,
    /// Start from the marks of FILE, which --export-marks wrote
    #[arg(long, value_name = "FILE")]
    pub import_marks: Option<PathBuf>,
    /// Write the marks to FILE at the end, for the next stream
    #[arg(long, value_name = "FILE")]
    pub export_marks: Option<PathBuf>,
}

/// The examples of `urd import verify`.
const VERIFY_EXAMPLE: &str = "Example:
  urd import verify git ../project --sample 1000";

/// The arguments of `urd import verify`.
#[derive(Debug, Args)]
pub struct VerifyArgs {
    /// What the import came from
    #[command(subcommand)]
    pub command: VerifyCommand,
}

/// The commands of `urd import verify`.
#[derive(Debug, Subcommand)]
pub enum VerifyCommand {
    /// Check each commit imported from a repository of git by the id of its tree
    #[command(after_help = VERIFY_GIT_HELP)]
    Git(VerifyGitArgs),
}

/// What the help of `urd import verify git` says after its options.
const VERIFY_GIT_HELP: &str = "\
For every commit the branches and tags of the repository of git reach that the source's map
names, git's id of the tree of its changeset must be the commit's tree. Each that is not is
listed, and the command fails. A sample checks some, drawn from a seed it says.

Examples:
  urd import verify git ../project
  urd import verify git ../project --sample 1000 --seed 42";

/// The arguments of `urd import verify git`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Args)]
pub struct VerifyGitArgs {
    /// The repository of git the import came from
    #[arg(value_name = "PATH")]
    pub path: PathBuf,
    /// The name of the source of the import
    #[arg(long, value_name = "NAME", default_value = "git")]
    pub source: String,
    /// Check N commits drawn over the whole history, instead of all
    #[arg(long, value_name = "N", value_parser = sample_size)]
    pub sample: Option<u64>,
    /// The seed of the sample's draw: the same seed draws the same commits
    #[arg(long, value_name = "SEED", requires = "sample")]
    pub seed: Option<u64>,
}

/// What the help of `urd export` says after its options.
const EXPORT_HELP: &str = "\
The report comes first: which commits, refs and tags imported from git won't come back with
the ids they had, and why. It goes to standard error, or with --json to standard output, the
stream then going to a file. A stream is never written to a terminal. `urd export git PATH`
writes git's own objects instead, every id as it was.

Examples:
  urd export --output project.stream
  urd export --ref main=master --exact | git -C ../copy fast-import
  urd export git ../copy.git --ref main=master";

/// The arguments of `urd export`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Args)]
pub struct ExportArgs {
    /// Where to export to, if not to a stream
    #[command(subcommand)]
    pub command: Option<ExportCommand>,
    /// Export this ref, as the branch BRANCH of git if given; given once or more, only the
    /// refs and tags given
    #[arg(long = "ref", value_name = "NAME[=BRANCH]", action = ArgAction::Append)]
    pub refs: Vec<String>,
    /// Export this tag; given once or more, only the refs and tags given
    #[arg(long = "tag", value_name = "NAME", action = ArgAction::Append)]
    pub tags: Vec<String>,
    /// Write the stream to FILE, instead of standard output
    #[arg(short, long, value_name = "FILE", conflicts_with = "report_only")]
    pub output: Option<PathBuf>,
    /// Write no stream, only the report
    #[arg(long)]
    pub report_only: bool,
    /// Fail, before anything is written, if a commit, a ref or a tag would not come back
    /// with the id it had
    #[arg(long)]
    pub exact: bool,
    /// Write each commit that would come back with another id to FILE, one JSON object a
    /// line
    #[arg(long, value_name = "FILE")]
    pub report_file: Option<PathBuf>,
    /// The target has this changeset already, as the commit GIT-ID: neither it nor its
    /// ancestors are written
    #[arg(long = "has", value_name = "CHANGESET=GIT-ID", action = ArgAction::Append)]
    pub has: Vec<String>,
}

/// The commands of `urd export`.
#[derive(Clone, Debug, PartialEq, Eq, Subcommand)]
pub enum ExportCommand {
    /// Write refs and tags, and their history, to a repository of git as its own objects:
    /// every commit, tree, blob and tag at the id it had
    #[command(after_help = EXPORT_GIT_HELP)]
    Git(ExportGitArgs),
}

/// What the help of `urd export git` says after its options.
const EXPORT_GIT_HELP: &str = "\
Each commit, tree, blob and tag is written as git's own object, in a pack that git indexes,
and each tree is checked first against git's tree of its changeset: a history imported from
git comes back with every id it had. A changeset made in Urd has no id to keep: it becomes
the commit its fields make. The refs and tags are set last, all at once, and read again.

The repository is made bare if nothing is at PATH. What it has already is not written again:
the commits its branches and tags hold that the source's map names, with their history, and
any object it holds.

Examples:
  urd export git ../copy.git
  urd export git ../copy.git --ref main=master --tag v1";

/// The arguments of `urd export git`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Args)]
pub struct ExportGitArgs {
    /// The repository of git: the top of its working directory, or a bare repository, made
    /// bare if nothing is there
    #[arg(value_name = "PATH")]
    pub path: PathBuf,
    /// Export this ref, as the branch BRANCH of git if given; given once or more, only the
    /// refs and tags given
    #[arg(long = "ref", value_name = "NAME[=BRANCH]", action = ArgAction::Append)]
    pub refs: Vec<String>,
    /// Export this tag; given once or more, only the refs and tags given
    #[arg(long = "tag", value_name = "NAME", action = ArgAction::Append)]
    pub tags: Vec<String>,
    /// The repository has this changeset already, as the commit GIT-ID: neither it nor its
    /// ancestors are written
    #[arg(long = "has", value_name = "CHANGESET=GIT-ID", action = ArgAction::Append)]
    pub has: Vec<String>,
    /// The source whose map says which changesets the commits of the repository's branches
    /// and tags are: they and their ancestors are not written
    #[arg(long, value_name = "NAME", default_value = "git")]
    pub source: String,
}

/// A number of readers: from 1 to 64.
fn readers(text: &str) -> Result<usize, String> {
    match text.parse::<usize>() {
        Ok(n) if (1..=64).contains(&n) => Ok(n),
        Ok(_) => Err("from 1 to 64 readers".to_owned()),
        Err(error) => Err(error.to_string()),
    }
}

/// The size of a sample: a number from 1.
fn sample_size(text: &str) -> Result<u64, String> {
    match text.parse::<u64>() {
        Ok(0) => Err("a sample is at least 1 commit".to_owned()),
        Ok(n) => Ok(n),
        Err(error) => Err(error.to_string()),
    }
}

/// A limit: a number from 1.
/// The longest span a command takes: about a hundred years.
const MAX_SPAN_DAYS: u64 = 36_525;

/// A span of time, a number then its unit: `m` for minutes, `h` for hours, `d` for days,
/// `w` for weeks, as `30d`.
fn span(text: &str) -> Result<Duration, String> {
    let unit = text
        .chars()
        .last()
        .ok_or_else(|| "a span is a number then m, h, d or w, as 30d".to_owned())?;
    let minutes = match unit {
        'm' => 1,
        'h' => 60,
        'd' => 24 * 60,
        'w' => 7 * 24 * 60,
        _ => {
            return Err(format!(
                "{text:?} is not a span: a number then m, h, d or w, as 30d"
            ));
        }
    };
    let count: u64 = text[..text.len() - 1]
        .parse()
        .map_err(|_| format!("{text:?} is not a span: a number then m, h, d or w, as 30d"))?;
    let minutes = count
        .checked_mul(minutes)
        .filter(|&minutes| minutes <= MAX_SPAN_DAYS * 24 * 60)
        .ok_or_else(|| format!("{text:?} is longer than a hundred years"))?;
    Ok(Duration::from_secs(minutes * 60))
}

/// The span a workspace lives, from now: at least a minute.
fn lifetime(text: &str) -> Result<Duration, String> {
    match span(text)? {
        Duration::ZERO => Err("a workspace lives at least a minute".to_owned()),
        lifetime => Ok(lifetime),
    }
}

/// When a workspace expires: `never`, or a span from now ([`lifetime`]).
fn expiry(text: &str) -> Result<Expiry, String> {
    if text == "never" {
        Ok(Expiry::Never)
    } else {
        lifetime(text).map(Expiry::After)
    }
}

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

/// The id of a region.
fn region_id(text: &str) -> Result<RegionId, String> {
    RegionId::new(text).map_err(|error| format!("not an id of a region: {error}"))
}

/// The name of a workspace.
fn workspace_name(text: &str) -> Result<WorkspaceName, String> {
    WorkspaceName::new(text).map_err(|error| format!("not a name of a workspace: {error}"))
}

/// The name of a ref or a tag.
fn ref_name(text: &str) -> Result<RefName, String> {
    RefName::new(text).map_err(|error| format!("not a name of a ref or a tag: {error}"))
}

/// The name of a user, as a rule of a ref names one.
fn user_name(text: &str) -> Result<String, String> {
    if urd_engine::is_user_name(text) {
        Ok(text.to_owned())
    } else {
        Err("not a user's name: 1 to 255 bytes, no comma, no control character".to_owned())
    }
}

/// Who may approve, as `--approve-by` gives it: `person`, `agent` or `either`, after
/// `USER=` for one user.
fn approve_by(text: &str) -> Result<(Option<String>, Approver), String> {
    let (user, word) = for_user(text)?;
    let approver = match word {
        "person" => Approver::Person,
        "agent" => Approver::Agent,
        "either" => Approver::Either,
        _ => return Err(format!("not person, agent or either: {word:?}")),
    };
    Ok((user, approver))
}

/// A model whose agents' approvals count, as `--approve-model` gives it: a pattern, after
/// `USER=` for one user.
fn approve_model(text: &str) -> Result<(Option<String>, ModelPattern), String> {
    let (user, pattern) = for_user(text)?;
    let pattern = ModelPattern::new(pattern).map_err(|error| error.to_string())?;
    Ok((user, pattern))
}

/// The user `text` names before its last `=`, if it names one, and what follows it.
fn for_user(text: &str) -> Result<(Option<String>, &str), String> {
    match text.rsplit_once('=') {
        None => Ok((None, text)),
        Some((user, rest)) => Ok((Some(user_name(user)?), rest)),
    }
}

/// How approvals count, as `--approval-counting` gives it.
fn counting(text: &str) -> Result<Counting, String> {
    match text {
        "per-identity" => Ok(Counting::PerIdentity),
        "per-person" => Ok(Counting::PerPerson),
        _ => Err(format!("not per-identity or per-person: {text:?}")),
    }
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

/// What the help of `urd attest` says after its options.
const ATTEST_HELP: &str = "\
An attestation says that its author vouches for a changeset: for its change, which a clean
rebase keeps, so that an approval holds after one and breaks with any change to the files;
or, with --tree, for its exact files, as CI says of what it built and ran; --tree-id names a
tree by its id, as a land refused for want of one names it. Its author is the
user of the token on a server, the configured name in a local repository. The same author
attesting the same kind of the same change or tree again replaces the attestation.

An agent attesting for its user gives its model with --provenance: the user and each of
their agents, by its model and id, keep one attestation each, and a ref's rule of approvals
says whose count. --revoke with --provenance revokes that agent's attestation.

--expires takes a span from now (30m, 12h, 7d, 2w) or a time: 2027-01-31 for the start of
that day in UTC, or 2027-01-31T12:00:00+01:00. Past it, the attestation is listed as
expired.

On a server, any token that reads the repository attests. An attestation is revoked by its
author, or with a token that administers the repository: --by names its author. A revoked
attestation stays, with who revoked it and when.";

/// The arguments of `urd attest`.
#[derive(Clone, Debug, PartialEq, Eq, Args)]
pub struct AttestArgs {
    /// The changeset whose change, or tree, to attest
    #[arg(value_name = "REVISION", required_unless_present = "tree_id")]
    pub revision: Option<String>,
    /// Attest the tree of this id instead, as a refused land onto a tested ref names it
    #[arg(
        long,
        value_name = "TREE",
        value_parser = tree_id,
        conflicts_with_all = ["revision", "tree"]
    )]
    pub tree_id: Option<TreeId>,
    /// The kind of attestation: a name such as approval, ci/linux or security-review
    #[arg(
        long,
        value_name = "KIND",
        value_parser = attestation_kind,
        default_value = "approval"
    )]
    pub kind: AttestationKind,
    /// Attest the changeset's tree, its exact files, instead of its change
    #[arg(long)]
    pub tree: bool,
    /// What to say of it, at most 4 KiB
    #[arg(long, value_name = "TEXT", conflicts_with = "revoke")]
    pub note: Option<String>,
    /// When it stops holding: a span from now, as 7d, or a time, as 2027-01-31
    #[arg(
        long,
        value_name = "WHEN",
        value_parser = crate::commands::attest::Expiry::parse,
        conflicts_with = "revoke"
    )]
    pub expires: Option<crate::commands::attest::Expiry>,
    /// Revoke the attestation of this kind instead: it stays, marked revoked
    #[arg(long)]
    pub revoke: bool,
    /// With --revoke, the author of the attestation, if not the caller
    #[arg(long, value_name = "USER", requires = "revoke")]
    pub by: Option<String>,
    /// The agent that attests for the user; with --revoke, the agent whose attestation is
    /// revoked, by its model and id
    #[command(flatten)]
    pub provenance: ProvenanceArgs,
}

/// The arguments of `urd attestations`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Args)]
pub struct AttestationsArgs {
    /// The changeset: @ if none is given
    #[arg(value_name = "REVISION")]
    pub revision: Option<String>,
}

/// The id of a tree, in hexadecimal.
fn tree_id(text: &str) -> Result<TreeId, String> {
    text.parse::<TreeId>()
        .map_err(|error| format!("not the id of a tree: {error}"))
}

/// The kind of an attestation.
fn attestation_kind(text: &str) -> Result<AttestationKind, String> {
    AttestationKind::new(text).map_err(|error| format!("not a kind of attestation: {error}"))
}

/// What the help of `urd attach` says after its options.
const ATTACH_HELP: &str = "\
An attachment is a file kept beside the history, outside every tree, such as the plan of a
piece of work, notes, or the context of a session: of the workspace the working copy
follows, unless --change names a changeset, whose change it is then tied to by its change
id, through amends and rebases, or --repo the repository. Each has a kind and a name, the
file's name if --name is absent; attaching the same kind and name again replaces it. It
holds at most 4 MiB, and a workspace, a change or the repository at most 64. The
attachments of a workspace go when it is deleted.

--show writes its bytes back, --remove removes it, --redact removes it and deletes its
bytes, and the log keeps who redacted it and why, but no longer names its contents. With
--show, --remove and --redact, --kind may be left out when one kind alone holds the name.

Each set, removal and redaction is a version of the attachment. --history lists them, newest
first, with who made each and when, and --show with --at writes back the bytes a set made,
until the attachment is redacted. A removed attachment keeps its history; a workspace
deleted takes the history of its attachments with it. `urd attachments --log` lists the
log of every subject's attachments.

Anyone who reads the repository reads its attachments: don't put secrets in attachments.
On a server, an attachment of a change is written with a token that writes the repository,
one of a workspace by its owner, one of the repository with a token that administers it,
and any is redacted with a token that administers it.";

/// The arguments of `urd attach`.
#[derive(Clone, Debug, PartialEq, Eq, Args)]
pub struct AttachArgs {
    /// The file to attach
    #[arg(
        value_name = "FILE",
        required_unless_present_any = ["remove", "show", "redact", "history"],
        conflicts_with_all = ["remove", "show", "redact", "history"]
    )]
    pub file: Option<PathBuf>,
    /// The kind: a name such as plan, notes or context; plan for a file attached, and the one
    /// that holds the name otherwise
    #[arg(long, value_name = "KIND", value_parser = attachment_kind)]
    pub kind: Option<AttachmentKind>,
    /// Its name, a path such as plans/next.md: the file's name if absent
    #[arg(long, value_name = "NAME", value_parser = attachment_name, requires = "file")]
    pub name: Option<AttachmentName>,
    /// What it is of
    #[command(flatten)]
    pub subject: SubjectArgs,
    /// Write the bytes of the attachment of this name instead
    #[arg(
        long,
        value_name = "NAME",
        value_parser = attachment_name,
        conflicts_with_all = ["remove", "redact", "history"]
    )]
    pub show: Option<AttachmentName>,
    /// With --show, the bytes as of this version, as --history lists them, not the current
    /// ones
    #[arg(long, value_name = "VERSION", requires = "show")]
    pub at: Option<u64>,
    /// List the versions of the attachment of this name instead, newest first
    #[arg(
        long,
        value_name = "NAME",
        value_parser = attachment_name,
        conflicts_with_all = ["remove", "redact"]
    )]
    pub history: Option<AttachmentName>,
    /// Remove the attachment of this name instead
    #[arg(
        long,
        value_name = "NAME",
        value_parser = attachment_name,
        conflicts_with = "redact"
    )]
    pub remove: Option<AttachmentName>,
    /// Redact the attachment of this name instead: remove it and delete its bytes
    #[arg(
        long,
        value_name = "NAME",
        value_parser = attachment_name,
        requires = "reason"
    )]
    pub redact: Option<AttachmentName>,
    /// With --redact, why, kept in the log: at most 4 KiB
    #[arg(long, value_name = "TEXT", requires = "redact")]
    pub reason: Option<String>,
}

/// What attachments are of: the working copy's workspace if none is named.
#[derive(Clone, Debug, Default, PartialEq, Eq, Args)]
#[group(multiple = false)]
pub struct SubjectArgs {
    /// Of the change of this changeset, by its change id, which amends and rebases keep
    #[arg(long, value_name = "REVISION")]
    pub change: Option<String>,
    /// Of this workspace, not the working copy's
    #[arg(long, value_name = "NAME", value_parser = workspace_name)]
    pub workspace: Option<WorkspaceName>,
    /// Of the repository
    #[arg(long)]
    pub repo: bool,
}

/// The arguments of `urd attachments`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Args)]
pub struct AttachmentsArgs {
    /// What they are of
    #[command(flatten)]
    pub subject: SubjectArgs,
    /// Of this kind alone
    #[arg(long, value_name = "KIND", value_parser = attachment_kind)]
    pub kind: Option<AttachmentKind>,
    /// List the log of attachments instead, oldest first: each set, removal, redaction and
    /// deletion of a workspace with its attachments, of every subject unless one is named
    #[arg(long)]
    pub log: bool,
    /// With --log, list at most N entries
    #[arg(long, value_name = "N", requires = "log", value_parser = limit)]
    pub limit: Option<usize>,
    /// With --log, list the entries after this sequence only
    #[arg(long, value_name = "SEQUENCE", requires = "log")]
    pub after: Option<u64>,
}

/// The kind of an attachment.
fn attachment_kind(text: &str) -> Result<AttachmentKind, String> {
    AttachmentKind::new(text).map_err(|error| format!("not a kind of attachment: {error}"))
}

/// The name of an attachment.
fn attachment_name(text: &str) -> Result<AttachmentName, String> {
    AttachmentName::new(text).map_err(|error| format!("not a name of attachment: {error}"))
}
