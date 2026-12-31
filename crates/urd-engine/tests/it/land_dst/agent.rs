//! The agents: each a task of the host, which loops making or keeping a workspace, reading
//! the files it changes at its base, committing a stack, and landing it; and what they all
//! write, the files of the base among them.
//!
//! What an agent must remember across a power cut, its workspace and the land it sent, it
//! keeps in the record, outside the simulated disk, as a client keeps its own state; after
//! a cut it sends its land again, and reads its workspace again.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use tokio::task::JoinSet;
use tokio::time::Instant;
use urd_derive::{GraphRecord, RootTree, derive};
use urd_engine::state::{decode_land_conflicts, index_key, land_conflicts_key};
use urd_engine::{
    Conflict, Engine, Error, LandRefusal, LandRequest, Landed, Refusal, RepoApi, WorkspaceName,
};
use urd_env::Env;
use urd_env::sim::{SimEnv, SimRng};
use urd_local::Local;
use urd_meta::{MetaBackend, Txn, Write};
use urd_store::ObjectBackend as _;
use urd_types::changeset::{Changeset, FileChange, FileChanges, FileKind, Person, Timestamp};
use urd_types::id::{ChangeId, ChangesetId, ContentId};
use urd_types::object::{Object as _, ObjectType};
use urd_types::path::RepoPath;
use urd_types::tree::Entry;

use super::check::Answer;
use super::server::Coalescer;
use super::{
    Made, Meant, Phase, Record, RefusedSides, Shared, SharedFile, Stack, lock, lock_rng, main_ref,
};

type Eng<M> = Engine<SimEnv, Local<SimEnv>, M>;

/// The manifest: a line for each of two hundred dependencies, which lands change one at a
/// time.
pub(crate) const MANIFEST: &str = "Cargo.toml";
/// The changelog, whose rule is `union`: lands add an entry under its header.
pub(crate) const CHANGELOG: &str = "CHANGELOG";
/// The version, one line: two lands that change it clash.
pub(crate) const VERSION: &str = "VERSION";
/// The tools: a line for each of a few tools, which lands bump or pin; two lands that
/// change a line two ways clash, and the agent refused settles it, keeping the ref's line.
/// The first tool's line is the codemods' alone: see [`codemod`].
pub(crate) const TOOLS: &str = "tools.toml";

/// The lines of the manifest.
const DEPENDENCIES: usize = 200;
/// The first line of the changelog.
pub(crate) const CHANGELOG_HEADER: &str = "# Changes\n";
/// The attributes file of the base.
pub(crate) const ATTRIBUTES: &[u8] = b"CHANGELOG union\n";
/// The directories that agents write files of their own in, beside each other.
const SPREAD: usize = 8;
/// The files each agent keeps in a directory of its own.
const OWN: usize = 3;
/// The agents whose directories share a directory: so that no directory holds them all.
const GROUP: usize = 32;
/// The tools of [`TOOLS`]: the first the codemods', the others any agent's.
const TOOL_LINES: usize = 3;
/// The agents that run codemods, at most, and how often each does when it works: all the
/// time, so that a run of a thousand agents, each landing once or twice, meets them.
const CODEMODS: usize = 16;
const CODEMOD_CHANCE: f64 = 1.0;
/// The lines of [`TOOLS`] before its first tool, and between two tools: lines no land
/// changes, so that each tool's line merges apart from the others.
const TOOLS_HEADER: [&str; 3] = ["# tools", "# each pinned or not", "# by the agents"];
const TOOL_GAP: usize = 3;

fn path(text: &str) -> RepoPath {
    RepoPath::new(text).unwrap()
}

/// The directory of agent `agent`'s own files.
pub(crate) fn own_dir(agent: usize) -> String {
    format!("own/g{:02}/a{agent:04}", agent / GROUP)
}

/// The index of the line of tool `tool` in [`TOOLS`].
pub(crate) fn tool_line(tool: usize) -> usize {
    TOOLS_HEADER.len() + tool * (TOOL_GAP + 1)
}

/// The tools file of the base: each tool at version 1.
fn base_tools() -> Vec<u8> {
    let mut lines: Vec<String> = TOOLS_HEADER.iter().map(|line| (*line).to_owned()).collect();
    for tool in 0..TOOL_LINES {
        lines.push(format!("tool{tool} = 1"));
        for gap in 0..TOOL_GAP {
            lines.push(format!("# {tool}.{gap}"));
        }
    }
    let mut text = lines.join("\n");
    text.push('\n');
    text.into_bytes()
}

/// The line of tool `tool` once bumped, or pinned if `pin` and not pinned yet, from `line`.
fn tool_changed(tool: usize, line: &str, pin: bool) -> String {
    let value = line.rsplit(" = ").next().unwrap_or("0");
    let (number, pinned) = match value.strip_suffix("-pinned") {
        Some(number) => (number, true),
        None => (value, false),
    };
    let number: u64 = number.parse().unwrap_or(0);
    if pin && !pinned {
        format!("tool{tool} = {number}-pinned")
    } else {
        format!("tool{tool} = {}", number + 1)
    }
}

/// The lines of `bytes`, each without its end.
pub(crate) fn lines_of(bytes: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(bytes)
        .lines()
        .map(str::to_owned)
        .collect()
}

/// The bytes of `lines`, each ended.
pub(crate) fn joined(lines: &[String]) -> Vec<u8> {
    let mut text = lines.join("\n");
    text.push('\n');
    text.into_bytes()
}

/// A file of fixed lines settled as an agent settles it once synced onto the ref: each line
/// the stack changed from `base` to `ours` and the ref left as at the base is the stack's;
/// every other line is the ref's, `head`.
pub(crate) fn settle_lines(base: &[u8], ours: &[u8], head: &[u8]) -> Vec<u8> {
    let (base, ours, head) = (lines_of(base), lines_of(ours), lines_of(head));
    let settled: Vec<String> = head
        .iter()
        .enumerate()
        .map(|(n, line)| match (base.get(n), ours.get(n)) {
            (Some(at_base), Some(mine)) if mine != at_base && line == at_base => mine.clone(),
            _ => line.clone(),
        })
        .collect();
    joined(&settled)
}

/// The text of line `n` of the manifest, written by `by`.
fn dependency(n: usize, by: &str) -> String {
    format!("dep{n:04} = \"{by}\"")
}

/// The files of the base, the first changeset of the ref.
pub(crate) fn base_files() -> BTreeMap<RepoPath, Vec<u8>> {
    let mut manifest = String::from("[dependencies]\n");
    for n in 0..DEPENDENCIES {
        manifest.push_str(&dependency(n, "0"));
        manifest.push('\n');
    }
    let mut files = BTreeMap::from([
        (path(MANIFEST), manifest.into_bytes()),
        (
            path(CHANGELOG),
            format!("{CHANGELOG_HEADER}- the start\n").into_bytes(),
        ),
        (path(VERSION), b"v0\n".to_vec()),
        (path(TOOLS), base_tools()),
        (path(".urdattributes"), ATTRIBUTES.to_vec()),
        (path("README"), b"read me\n".to_vec()),
    ]);
    for dir in 0..SPREAD {
        files.insert(path(&format!("spread/d{dir}/seed")), b"seed\n".to_vec());
    }
    files
}

/// Whether `path` is a file that many agents change.
pub(crate) fn is_shared(path: &RepoPath) -> bool {
    [MANIFEST, CHANGELOG, VERSION, TOOLS].contains(&path.as_str())
}

/// The manifest `bytes` with its line of dependency `n` made `text`.
pub(crate) fn set_line(bytes: &[u8], n: usize, text: &str) -> Vec<u8> {
    let text_of = String::from_utf8_lossy(bytes);
    let mut lines: Vec<&str> = text_of.lines().collect();
    if let Some(line) = lines.get_mut(n + 1) {
        *line = text;
    }
    let mut out = lines.join("\n");
    out.push('\n');
    out.into_bytes()
}

/// The line of dependency `n` in the manifest `bytes`.
pub(crate) fn line_of(bytes: &[u8], n: usize) -> String {
    String::from_utf8_lossy(bytes)
        .lines()
        .nth(n + 1)
        .unwrap_or_default()
        .to_owned()
}

/// The entries of the changelog `bytes`: its lines after the header.
pub(crate) fn entries(bytes: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(bytes)
        .lines()
        .skip(1)
        .map(str::to_owned)
        .collect()
}

/// What an agent remembers.
#[derive(Clone, Debug, Default)]
pub(crate) struct State {
    /// Its workspace, if it has one.
    workspace: Option<WorkspaceName>,
    /// The number of the last workspace it made.
    made_workspaces: u64,
    /// The number of its last edit, which its contents carry.
    serial: u64,
    /// The land it sent and has no answer to yet.
    landing: Option<Landing>,
    /// How far its clock is from the true one, in milliseconds.
    skew: Option<i64>,
    /// The answers `busy` its land in flight got.
    busy: usize,
    /// Whether it stopped, the run over.
    done: bool,
}

impl State {
    /// Whether the agent stopped.
    pub(crate) fn finished(&self) -> bool {
        self.done
    }
}

/// A land sent: the request, and the top of its stack.
#[derive(Clone, Debug)]
struct Landing {
    request: LandRequest,
    top: ChangesetId,
}

/// Why an agent's step stopped: a call failed, for the disk or the repository stopped.
struct Failed;

impl From<Error> for Failed {
    fn from(_: Error) -> Self {
        Self
    }
}

/// The task of agent `agent`, until the run has its lands and the agent has no land in
/// flight.
pub(crate) async fn run<M: MetaBackend>(
    agent: usize,
    env: SimEnv,
    engine: Eng<M>,
    local: Local<SimEnv>,
    durable: Arc<Coalescer>,
    record: Shared,
    rng: Arc<Mutex<SimRng>>,
) {
    loop {
        let landing = {
            let mut record = lock(&record);
            if record.phase == Phase::Running && record.enough() {
                record.phase = Phase::Draining;
            }
            let stop = record.phase >= Phase::Draining;
            let state = &mut record.agents[agent];
            if stop && state.landing.is_none() {
                state.done = true;
                return;
            }
            state.landing.clone()
        };
        let pause = lock_rng(&rng).duration(Duration::ZERO, Duration::from_millis(30));
        tokio::time::sleep(pause).await;
        let worked = match landing {
            Some(landing) => {
                let with = With {
                    env: &env,
                    engine: &engine,
                    local: &local,
                    shared: &record,
                    rng: &rng,
                };
                land(agent, &with, &durable, landing).await
            }
            None => work(agent, &env, &engine, &local, &record, &rng).await,
        };
        if worked.is_err() {
            lock(&record).stats.failed_calls += 1;
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

/// What an agent works with.
struct With<'a, M> {
    env: &'a SimEnv,
    engine: &'a Eng<M>,
    local: &'a Local<SimEnv>,
    shared: &'a Shared,
    rng: &'a Mutex<SimRng>,
}

/// A change an agent draws.
#[derive(Clone, Copy, Debug)]
enum Edit {
    /// A file of its own directory, written or removed.
    Own(usize),
    /// A file of its own in a directory every agent writes in.
    Spread(usize),
    /// A line of the manifest.
    Manifest(usize),
    /// An entry of the changelog.
    Changelog,
    /// The version.
    Version,
    /// A tool, bumped or pinned.
    Tool(usize, bool),
}

impl Edit {
    fn path(self, agent: usize) -> RepoPath {
        match self {
            Self::Own(n) => path(&format!("{}/f{n}", own_dir(agent))),
            Self::Spread(dir) => path(&format!("spread/d{dir}/a{agent:04}")),
            Self::Manifest(_) => path(MANIFEST),
            Self::Changelog => path(CHANGELOG),
            Self::Version => path(VERSION),
            Self::Tool(..) => path(TOOLS),
        }
    }
}

/// The edits of a stack: one to three changesets, each of one or two changes, no path
/// twice.
fn draw(rng: &mut SimRng, agent: usize) -> Vec<Vec<Edit>> {
    let len = match rng.below(10) {
        0..=5 => 1,
        6..=8 => 2,
        _ => 3,
    };
    let mut used = BTreeSet::new();
    let mut stack = Vec::new();
    for _ in 0..len {
        let mut changeset = Vec::new();
        for _ in 0..=rng.below(2) {
            let edit = match rng.below(1000) {
                0..=816 => Edit::Own(rng.index(OWN)),
                817..=956 => Edit::Spread(rng.index(SPREAD)),
                957..=976 => Edit::Manifest(rng.index(DEPENDENCIES)),
                977..=991 => Edit::Changelog,
                992..=996 => Edit::Version,
                _ => Edit::Tool(1 + rng.index(TOOL_LINES - 1), rng.chance(0.5)),
            };
            if used.insert(edit.path(agent)) {
                changeset.push(edit);
            }
        }
        if !changeset.is_empty() {
            stack.push(changeset);
        }
    }
    stack
}

/// The workspace of the agent, made at the ref's head if it has none.
async fn workspace<M: MetaBackend>(
    agent: usize,
    engine: &Eng<M>,
    record: &Shared,
) -> Result<WorkspaceName, Failed> {
    if let Some(name) = lock(record).agents[agent].workspace.clone() {
        return Ok(name);
    }
    let head = engine.reference(&main_ref()).await?.ok_or(Failed)?.head;
    let name = {
        let mut record = lock(record);
        let state = &mut record.agents[agent];
        state.made_workspaces += 1;
        WorkspaceName::new(format!("a{agent}.{}", state.made_workspaces)).unwrap()
    };
    engine.make_workspace(&name, Some(head), None).await?;
    lock(record).agents[agent].workspace = Some(name.clone());
    Ok(name)
}

/// One edit of the agent: its workspace read, a stack drawn, the files it changes read at
/// its base, the stack committed; then the land is what it has to do.
#[expect(
    clippy::too_many_lines,
    reason = "one step of an agent, from its workspace to the land it will send"
)]
async fn work<M: MetaBackend>(
    agent: usize,
    env: &SimEnv,
    engine: &Eng<M>,
    local: &Local<SimEnv>,
    record: &Shared,
    rng: &Mutex<SimRng>,
) -> Result<(), Failed> {
    let name = workspace(agent, engine, record).await?;
    // Its stack in its workspace's bubble, as an agent's working copy writes it.
    let engine = &engine.in_workspace(&name);
    let Some(now) = engine.workspace(&name).await? else {
        // A power cut took back its making.
        lock(record).agents[agent].workspace = None;
        return Ok(());
    };
    let Some(base) = now.head else {
        lock(record).agents[agent].workspace = None;
        return Ok(());
    };
    // A stack it committed before a power cut took the answer, or the settling that followed
    // its refusal: it lands it now. Refused for clashes, it may land this time, settled by
    // what the ref learned since.
    {
        let mut record = lock(record);
        let again = record
            .stacks
            .get(&base)
            .filter(|stack| stack.agent == agent)
            .map(|stack| (stack.meant, stack.ids.clone()));
        if let Some((meant, ids)) = again {
            if meant == Meant::Land {
                for id in &ids {
                    record.refused.remove(id);
                }
            }
            record.agents[agent].landing = Some(Landing {
                request: request(name, now.version, false),
                top: base,
            });
            return Ok(());
        }
    }
    let (edits, kind, squash, serial, skew) = {
        let mut rng = lock_rng(rng);
        let edits = draw(&mut rng, agent);
        let kind = match rng.below(1000) {
            0..=4 => Meant::Merge,
            5..=7 => Meant::Snapshot,
            _ => Meant::Land,
        };
        let squash = rng.chance(0.1);
        let mut record = lock(record);
        let state = &mut record.agents[agent];
        state.serial += 1;
        let skew = *state
            .skew
            .get_or_insert_with(|| i64::try_from(rng.below(7_200_000)).unwrap() - 3_600_000);
        (edits, kind, squash, state.serial, skew)
    };
    if kind == Meant::Snapshot {
        return snapshot(agent, engine, local, record, base, serial).await;
    }
    let codemods = CODEMODS.min(lock(record).config().agents / 4);
    if agent < codemods && lock_rng(rng).chance(CODEMOD_CHANCE) {
        return codemod(agent, engine, record, rng, serial, skew).await;
    }
    // What the files it changes hold at its base.
    let mut read: BTreeMap<RepoPath, Option<Vec<u8>>> = BTreeMap::new();
    for edit in edits.iter().flatten() {
        let at = edit.path(agent);
        let found = match engine.entry(base, &at).await? {
            Some(Entry::File { content, .. }) => match edit {
                Edit::Manifest(_) | Edit::Changelog | Edit::Version | Edit::Tool(..) => {
                    Some(engine.read_content(content).await?.ok_or(Failed)?)
                }
                _ => Some(Vec::new()),
            },
            _ => None,
        };
        read.insert(at, found);
    }
    let by = format!("a{agent}.{serial}");
    let millis = i64::try_from(
        env.now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap()
        + skew;
    let mut contents = Vec::new();
    let mut parent = base;
    let mut encoded = Vec::new();
    let mut made = Vec::new();
    let root = lock(record).base.ok_or(Failed)?;
    let (changesets, merge_at) = (edits.len(), edits.len() - 1);
    let mut has_merge = false;
    for (place, edits) in edits.into_iter().enumerate() {
        let mut changes = BTreeMap::new();
        let mut shared = BTreeMap::new();
        let mut file_changes = BTreeMap::new();
        for edit in edits {
            let at = edit.path(agent);
            let before = read.get(&at).cloned().flatten();
            let written = match edit {
                Edit::Own(_) if before.is_some() && lock_rng(rng).chance(0.15) => None,
                Edit::Own(_) | Edit::Spread(_) => Some(format!("{by} {at}\n").into_bytes()),
                Edit::Manifest(line) => {
                    let base_bytes = before.clone().unwrap_or_default();
                    let ours = set_line(&base_bytes, line, &dependency(line, &by));
                    shared.insert(
                        at.clone(),
                        SharedFile {
                            base: base_bytes,
                            ours: ours.clone(),
                            line: Some(line),
                        },
                    );
                    Some(ours)
                }
                Edit::Changelog => {
                    let base_bytes = before.clone().unwrap_or_default();
                    let rest = base_bytes
                        .strip_prefix(CHANGELOG_HEADER.as_bytes())
                        .unwrap_or(&base_bytes);
                    let ours = [
                        CHANGELOG_HEADER.as_bytes(),
                        format!("- {by}\n").as_bytes(),
                        rest,
                    ]
                    .concat();
                    shared.insert(
                        at.clone(),
                        SharedFile {
                            base: base_bytes,
                            ours: ours.clone(),
                            line: None,
                        },
                    );
                    Some(ours)
                }
                Edit::Tool(tool, pin) => {
                    let base_bytes = before.clone().unwrap_or_default();
                    let mut lines = lines_of(&base_bytes);
                    if let Some(line) = lines.get_mut(tool_line(tool)) {
                        *line = tool_changed(tool, line, pin);
                    }
                    let ours = joined(&lines);
                    shared.insert(
                        at.clone(),
                        SharedFile {
                            base: base_bytes,
                            ours: ours.clone(),
                            line: None,
                        },
                    );
                    Some(ours)
                }
                Edit::Version => {
                    let ours = format!("v{by}\n").into_bytes();
                    shared.insert(
                        at.clone(),
                        SharedFile {
                            base: before.clone().unwrap_or_default(),
                            ours: ours.clone(),
                            line: None,
                        },
                    );
                    Some(ours)
                }
            };
            let change = match &written {
                Some(bytes) => FileChange::Change {
                    content: ContentId::of(bytes),
                    size: bytes.len() as u64,
                    kind: FileKind::Regular,
                    copy_from: None,
                },
                None => FileChange::Delete,
            };
            changes.insert(
                at.clone(),
                written.as_ref().map(|bytes| ContentId::of(bytes)),
            );
            file_changes.insert(at, change);
            contents.extend(written);
        }
        let mut changeset = Changeset::new(
            Person {
                name: format!("agent {agent}"),
                email: format!("a{agent}@example.com"),
            },
            Timestamp {
                millis: millis + i64::try_from(place).unwrap(),
                offset_minutes: i16::try_from(skew / 3_600_000 * 60).unwrap_or(0),
            },
        );
        changeset.parents = vec![parent];
        if kind == Meant::Merge && place == merge_at && root != parent {
            changeset.parents.push(root);
            has_merge = true;
        }
        changeset.message = format!("{by}: {place} of {changesets}");
        let mut id_bytes = [0; ChangeId::LEN];
        lock_rng(rng).fill(&mut id_bytes);
        let change_id = ChangeId::from_bytes(id_bytes);
        changeset.change_id = Some(change_id);
        changeset.file_changes = FileChanges::Inline(file_changes);
        let bytes = changeset.to_bytes();
        let id = ChangesetId::from_hash(ObjectType::Changeset.hash(&bytes));
        encoded.push(bytes);
        made.push((
            id,
            Made {
                changes,
                shared,
                change_id,
            },
        ));
        parent = id;
    }
    let meant = if has_merge { Meant::Merge } else { Meant::Land };
    engine.put_contents(contents).await?;
    let ids: Vec<ChangesetId> = made.iter().map(|(id, _)| *id).collect();
    let top = parent;
    {
        let mut record = lock(record);
        record.made.extend(made);
        record.stacks.insert(
            top,
            Stack {
                agent,
                workspace: name.clone(),
                base,
                ids,
                meant,
            },
        );
    }
    match engine.create_changesets(&name, encoded, now.version).await {
        Ok(created) => {
            lock(record).agents[agent].landing = Some(Landing {
                request: request(name, created.version, squash),
                top,
            });
            Ok(())
        }
        Err(Error::Moved { .. }) => Ok(()),
        Err(error @ Error::Failed(_)) => Err(error.into()),
        Err(error) => {
            lock(record).violation(format!(
                "agent {agent} could not commit its stack on {name}: {error}"
            ));
            Ok(())
        }
    }
}

/// The request to land the workspace `name` at `expected` onto the ref.
fn request(name: WorkspaceName, expected: u64, squash: bool) -> LandRequest {
    LandRequest {
        workspace: name,
        expected,
        onto: main_ref(),
        squash,
        message: None,
        agent: None,
    }
}

/// A snapshot made known by hand on `base`, as a later version of the repository may, and
/// a workspace of its own at it, whose land must be refused.
async fn snapshot<M: MetaBackend>(
    agent: usize,
    engine: &Eng<M>,
    local: &Local<SimEnv>,
    record: &Shared,
    base: ChangesetId,
    serial: u64,
) -> Result<(), Failed> {
    let at = path(&format!("{}/snapshot", own_dir(agent)));
    let bytes = format!("a{agent}.{serial} snapshot\n").into_bytes();
    engine.put_contents(vec![bytes.clone()]).await?;
    let mut changeset = Changeset::new(
        Person {
            name: format!("agent {agent}"),
            email: format!("a{agent}@example.com"),
        },
        Timestamp {
            millis: i64::try_from(serial).unwrap(),
            offset_minutes: 0,
        },
    );
    changeset.parents = vec![base];
    changeset.snapshot = true;
    changeset.message = format!("a{agent}.{serial}: a snapshot");
    changeset.file_changes = FileChanges::Inline(BTreeMap::from([(
        at.clone(),
        FileChange::Change {
            content: ContentId::of(&bytes),
            size: bytes.len() as u64,
            kind: FileKind::Regular,
            copy_from: None,
        },
    )]));
    let encoded = changeset.to_bytes();
    let id = ChangesetId::from_hash(ObjectType::Changeset.hash(&encoded));
    local
        .put(ObjectType::Changeset, id.hash(), encoded)
        .await
        .map_err(|_| Failed)?;
    derive::<RootTree, _>(local, id).await.map_err(|_| Failed)?;
    derive::<GraphRecord, _>(local, id)
        .await
        .map_err(|_| Failed)?;
    local
        .meta()
        .txn(Txn::new(
            Vec::new(),
            vec![Write::Put(index_key(id), Vec::new())],
        ))
        .await
        .map_err(|_| Failed)?;
    let name = {
        let mut record = lock(record);
        let state = &mut record.agents[agent];
        state.made_workspaces += 1;
        WorkspaceName::new(format!("a{agent}.{}", state.made_workspaces)).unwrap()
    };
    let info = engine.make_workspace(&name, Some(id), None).await?;
    let mut record = lock(record);
    record.made.insert(
        id,
        Made {
            changes: BTreeMap::from([(at, Some(ContentId::of(&bytes)))]),
            shared: BTreeMap::new(),
            change_id: ChangeId::from_bytes([0; 16]),
        },
    );
    record.stacks.insert(
        id,
        Stack {
            agent,
            workspace: name.clone(),
            base,
            ids: vec![id],
            meant: Meant::Snapshot,
        },
    );
    record.agents[agent].landing = Some(Landing {
        request: request(name, info.version, false),
        top: id,
    });
    Ok(())
}

/// How an agent sends a land.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Send {
    /// Once.
    Once,
    /// Once, then again after a timeout, the first still in flight.
    Again,
    /// Twice at once.
    Twice,
    /// After a timeout, the first send lost.
    Late,
}

/// Sends the land `landing`, as the seed says, and acts on the answers.
async fn land<M: MetaBackend>(
    agent: usize,
    with: &With<'_, M>,
    durable: &Coalescer,
    landing: Landing,
) -> Result<(), Failed> {
    let engine = with.engine;
    let faults = lock(with.shared).config().faults;
    let (how, timeout, again, settles) = {
        let mut rng = lock_rng(with.rng);
        let how = if faults {
            match rng.below(100) {
                0..=84 => Send::Once,
                85..=90 => Send::Again,
                91..=95 => Send::Twice,
                _ => Send::Late,
            }
        } else {
            Send::Once
        };
        (
            how,
            rng.duration(Duration::from_millis(1), Duration::from_millis(40)),
            rng.chance(0.1),
            rng.chance(0.9),
        )
    };
    let mut copies = JoinSet::new();
    let send = |copies: &mut JoinSet<_>, n: usize| {
        let engine = engine.clone();
        let request = landing.request.clone();
        copies.spawn(async move {
            let begun = Instant::now();
            let answer = engine.land(request).await;
            let answered = Instant::now();
            (
                n,
                Sent {
                    begun,
                    answered,
                    answer,
                },
            )
        });
    };
    match how {
        Send::Once => send(&mut copies, 0),
        Send::Again => {
            send(&mut copies, 0);
            tokio::time::sleep(timeout).await;
            send(&mut copies, 1);
        }
        Send::Twice => {
            send(&mut copies, 0);
            send(&mut copies, 1);
        }
        Send::Late => {
            tokio::time::sleep(timeout).await;
            send(&mut copies, 0);
        }
    }
    let mut answers = Vec::new();
    while let Some(joined) = copies.join_next().await {
        if let Ok(answer) = joined {
            answers.push(answer);
        }
    }
    answers.sort_by_key(|(n, _)| *n);
    let copies: Vec<Sent> = answers.into_iter().map(|(_, copy)| copy).collect();
    same_answers(agent, &mut lock(with.shared), &landing, &copies);
    let answers: Vec<Result<Landed, Error>> = copies.into_iter().map(|copy| copy.answer).collect();
    // A land answered as landed is the server's promise that it is durable: the model holds
    // it to that from the answer on, before the agent waits for anything.
    if let Some(landed) = answers.iter().find_map(|answer| answer.as_ref().ok())
        && !landed.up_to_date()
    {
        lock(with.shared).answers.push(Answer::Landed {
            request: landing.request.clone(),
            landed: Box::new(landed.clone()),
        });
    }
    // What the other answers showed is durable before the agent acts on them, as a
    // server's answers wait for it.
    if durable.settle().await.is_err() {
        return Err(Failed);
    }
    let next = act(
        agent,
        &mut lock(with.shared),
        how,
        &landing,
        &answers,
        again,
        settles,
    );
    match next {
        Next::Done => Ok(()),
        Next::Again => Err(Failed),
        Next::Settle(stack, conflicts) => {
            let settled = settle(agent, with, &landing, &stack, conflicts).await;
            if settled.is_err() {
                lock(with.shared).agents[agent].workspace = None;
            }
            settled
        }
    }
}

/// A copy of a land an agent sent: when it was sent and answered, and its answer.
struct Sent {
    begun: Instant,
    answered: Instant,
    answer: Result<Landed, Error>,
}

/// Whether `answer` leaves the land's fate unknown: it may have landed.
fn unknown(answer: &Result<Landed, Error>) -> bool {
    matches!(
        answer,
        Err(Error::Failed(_) | Error::Refused(Refusal::ChangedDuringCall))
    )
}

/// Checks that the copies of the land `landing` got the first one's answer: two copies on
/// their way at once got one answer, and a copy sent once another landed got its answer,
/// unless its own fate is unknown. Two times the same are taken as neither before the
/// other.
fn same_answers(agent: usize, record: &mut Record, landing: &Landing, copies: &[Sent]) {
    let landed =
        |answer: &Result<Landed, Error>| answer.as_ref().is_ok_and(|one| !one.up_to_date());
    let alike = |one: &Result<Landed, Error>, other: &Result<Landed, Error>| match (one, other) {
        (Ok(one), Ok(other)) => one == other,
        (Err(one), Err(other)) => format!("{one:?}") == format!("{other:?}"),
        _ => false,
    };
    for (n, one) in copies.iter().enumerate() {
        for other in &copies[n + 1..] {
            let (first, then) = if one.begun <= other.begun {
                (one, other)
            } else {
                (other, one)
            };
            let together = then.begun < first.answered;
            let after_landed =
                then.begun > first.answered && landed(&first.answer) && !unknown(&then.answer);
            if !(together || after_landed) {
                continue;
            }
            record.stats.copies_checked += 1;
            if !alike(&first.answer, &then.answer) {
                let when = if together {
                    "at once"
                } else {
                    "after it landed"
                };
                record.violation(format!(
                    "agent {agent}'s land of {} sent again {when} got another answer: {:?}, \
                     then {:?}",
                    landing.top, first.answer, then.answer
                ));
            }
        }
    }
}

/// What an agent does once its land is answered.
enum Next {
    /// Nothing more.
    Done,
    /// Sends the land again.
    Again,
    /// Settles the stack refused for these clashes, and lands again.
    Settle(Stack, Vec<Conflict>),
}

/// Checks the answers `answers` to the land `landing` sent `how`, and acts on them.
#[expect(
    clippy::too_many_lines,
    reason = "every answer a land can get, each checked and acted on"
)]
fn act(
    agent: usize,
    record: &mut Record,
    how: Send,
    landing: &Landing,
    answers: &[Result<Landed, Error>],
    again: bool,
    settles: bool,
) -> Next {
    match how {
        Send::Once => {}
        Send::Again => record.stats.resent += 1,
        Send::Twice => record.stats.duplicated += 1,
        Send::Late => record.stats.lost_sends += 1,
    }
    let Some(stack) = record.stacks.get(&landing.top).cloned() else {
        record.violation(format!(
            "agent {agent} lands {}, which it never made",
            landing.top
        ));
        return Next::Done;
    };
    let landed: Vec<&Landed> = answers.iter().filter_map(|a| a.as_ref().ok()).collect();
    let conflicts: Vec<&Vec<Conflict>> = answers
        .iter()
        .filter_map(|answer| match answer {
            Err(Error::Refused(Refusal::Land(why))) => match &**why {
                LandRefusal::Conflicts(conflicts) => Some(conflicts),
                _ => None,
            },
            _ => None,
        })
        .collect();
    let mut planted = None;
    let mut moved = None;
    let mut unknown = false;
    // Whether a copy's fate is unknown: it may have landed.
    let mut maybe_landed = false;
    for answer in answers {
        match answer {
            Ok(_) => {}
            Err(Error::Refused(Refusal::Land(why))) => match &**why {
                LandRefusal::Conflicts(_) => {}
                LandRefusal::Snapshot { id } => planted = Some((Meant::Snapshot, *id)),
                LandRefusal::StackHasMerge { id } => planted = Some((Meant::Merge, *id)),
                LandRefusal::Busy => {
                    record.stats.busy += 1;
                    record.agents[agent].busy += 1;
                    unknown = true;
                }
                other => {
                    let what = format!(
                        "agent {agent}'s land of {} was refused: {other}",
                        landing.top
                    );
                    record.violation(what);
                }
            },
            Err(Error::Moved { now }) => moved = Some(*now),
            Err(Error::Failed(_) | Error::Refused(Refusal::ChangedDuringCall)) => {
                unknown = true;
                maybe_landed = true;
            }
            Err(error) => {
                let what = format!("agent {agent}'s land of {} failed: {error}", landing.top);
                record.violation(what);
            }
        }
    }
    let state_landing = &mut record.agents[agent].landing;
    if let Some(&first) = landed.first() {
        *state_landing = None;
        // Copies answered at different times: each answer that the stack is on the ref
        // already names the ref as it was then.
        let same = |other: &Landed| {
            if other.up_to_date() && first.up_to_date() {
                other.workspace == first.workspace
            } else {
                other == first
            }
        };
        if !landed.iter().all(|other| same(other)) {
            let what =
                format!("agent {agent}'s copies of one land were answered differently: {landed:?}");
            record.violation(what);
        }
        if planted.is_some() {
            let what = format!(
                "agent {agent}'s land of {} was answered landed and refused: {answers:?}",
                landing.top
            );
            record.violation(what);
        }
        // One copy refused for clashes, a later one landed: settled by a resolution the ref
        // learned in between, or onto a head that no longer clashes. The refusal was true
        // when it was made.
        if let Some(&conflicts) = conflicts.first() {
            record.stats.refused_then_landed += 1;
            record.answers.push(Answer::Refused {
                top: landing.top,
                conflicts: conflicts.clone(),
                theirs: Vec::new(),
            });
        }
        if first.up_to_date() {
            // Its stack is on the ref already: landed before a power cut took the answer.
            return Next::Done;
        }
        record.stats.landed += 1;
        if first.squashed {
            record.stats.squashed += 1;
        }
        let busy = std::mem::take(&mut record.agents[agent].busy);
        if !first.merged.is_empty() {
            record.stats.merged_lands += 1;
            *record.stats.busy_before_merged.entry(busy).or_default() += 1;
        }
        // Its workspace is at what it landed; now and then it starts again at the head.
        if again {
            record.agents[agent].workspace = None;
        }
    } else if let Some(&conflicts) = conflicts.first() {
        *state_landing = None;
        record.stats.refused += 1;
        // Refused for good, unless a copy whose fate is unknown landed after the refusal.
        if !maybe_landed {
            record.refused.extend(stack.ids.iter().copied());
        }
        if stack.meant != Meant::Land {
            let what = format!(
                "agent {agent}'s stack of {} holds a {:?}, and was refused for clashes",
                landing.top, stack.meant
            );
            record.violation(what);
        }
        let conflicts = conflicts.clone();
        if settles
            && conflicts
                .iter()
                .all(|conflict| conflict.path.as_str() == TOOLS)
        {
            return Next::Settle(stack, conflicts);
        }
        record.agents[agent].workspace = None;
        record.answers.push(Answer::Refused {
            top: landing.top,
            conflicts,
            theirs: Vec::new(),
        });
    } else if let Some((meant, id)) = planted {
        *state_landing = None;
        record.stats.refused_planted += 1;
        record.refused.extend(stack.ids.iter().copied());
        let named = match meant {
            Meant::Snapshot => id == landing.top,
            _ => stack.ids.contains(&id),
        };
        if meant != stack.meant || !named {
            let what = format!(
                "agent {agent}'s stack of {} ({:?}) was refused as holding a {meant:?} at {id}",
                landing.top, stack.meant
            );
            record.violation(what);
        }
        if meant == Meant::Merge {
            record.agents[agent].workspace = None;
        }
    } else if let Some(now) = moved {
        *state_landing = None;
        record.stats.lost_stacks += 1;
        match now {
            // A power cut took back the creation of the stack, or the making of the
            // workspace: the agent reads its workspace again, or makes one.
            Some(now) if now.version < landing.request.expected => {}
            None => record.agents[agent].workspace = None,
            now => {
                let what = format!(
                    "agent {agent}'s land of {} at version {} found its workspace moved to \
                     {now:?}, and not by the land",
                    landing.top, landing.request.expected
                );
                record.violation(what);
                record.agents[agent].workspace = None;
            }
        }
    } else {
        // No answer says what became of the land: it is sent again.
        if unknown {
            record.stats.unknown += 1;
        }
        return Next::Again;
    }
    Next::Done
}

/// Settles a land refused for clashes in [`TOOLS`] alone, as its author would: reads what
/// the server remembered of the refusal, syncs onto the ref's head with each file the stack
/// changed settled (the ref's line kept where both changed one), and lands again from the
/// same workspace, so that the server learns from it.
#[expect(
    clippy::too_many_lines,
    reason = "a refusal read, each file settled, the stack committed again"
)]
async fn settle<M: MetaBackend>(
    agent: usize,
    with: &With<'_, M>,
    landing: &Landing,
    stack: &Stack,
    conflicts: Vec<Conflict>,
) -> Result<(), Failed> {
    let name = landing.request.workspace.clone();
    let engine = &with.engine.in_workspace(&name);
    let shared = with.shared;
    let mine = |path: &RepoPath| -> Option<SharedFile> {
        let record = lock(shared);
        stack
            .ids
            .iter()
            .filter_map(|id| record.made.get(id))
            .find_map(|made| made.shared.get(path).cloned())
    };
    // What the server remembered of the refusal, against what the agent knows of its stack.
    let key = land_conflicts_key(&name);
    let read = with.local.meta().get(&key).await.map_err(|_| Failed);
    let records = match read {
        Ok(read) => read.value.map_or_else(Vec::new, |entry| {
            decode_land_conflicts(&key, &entry.value).unwrap_or_default()
        }),
        Err(failed) => {
            lock(shared).answers.push(Answer::Refused {
                top: landing.top,
                conflicts,
                theirs: Vec::new(),
            });
            return Err(failed);
        }
    };
    let mut theirs = Vec::new();
    let mut sides = BTreeMap::new();
    let mut problems = Vec::new();
    for conflict in &conflicts {
        let Some(file) = records
            .iter()
            .find(|file| file.path == conflict.path && file.onto == main_ref())
        else {
            continue;
        };
        let Some(known) = mine(&conflict.path) else {
            continue;
        };
        if file.base != Some(ContentId::of(&known.base)) || file.ours != ContentId::of(&known.ours)
        {
            problems.push(format!(
                "the refusal of {}'s land of {} remembers {} with base {:?} and ours {}, and \
                 the stack has {} and {}",
                name,
                landing.top,
                file.path,
                file.base,
                file.ours,
                ContentId::of(&known.base),
                ContentId::of(&known.ours)
            ));
        }
        theirs.push((file.path.clone(), file.theirs));
        if let Some(bytes) = engine.read_content(file.theirs).await? {
            sides.insert(
                file.path.clone(),
                RefusedSides {
                    base: known.base,
                    ours: known.ours,
                    theirs: bytes,
                },
            );
        }
    }
    {
        let mut record = lock(shared);
        for problem in problems {
            record.violation(problem);
        }
        record.stats.records_read += sides.len();
        record
            .refusals
            .entry(name.as_str().to_owned())
            .or_default()
            .extend(sides);
        record.answers.push(Answer::Refused {
            top: landing.top,
            conflicts,
            theirs,
        });
    }
    // Synced onto the head, each file settled.
    let head = engine.reference(&main_ref()).await?.ok_or(Failed)?.head;
    let serial = {
        let mut record = lock(shared);
        let state = &mut record.agents[agent];
        state.serial += 1;
        state.serial
    };
    let by = format!("a{agent}.{serial}");
    let paths: BTreeSet<RepoPath> = {
        let record = lock(shared);
        stack
            .ids
            .iter()
            .filter_map(|id| record.made.get(id))
            .flat_map(|made| {
                made.changes
                    .iter()
                    .map(|(path, content)| (path.clone(), content.is_some()))
            })
            .filter(|(_, written)| *written)
            .map(|(path, _)| path)
            .collect()
    };
    let mut changes = BTreeMap::new();
    let mut settled_shared = BTreeMap::new();
    let mut contents = Vec::new();
    for at in paths {
        let now = match engine.entry(head, &at).await? {
            Some(Entry::File { content, .. }) => Some(content),
            _ => None,
        };
        let written = if let Some(known) = mine(&at) {
            let head_bytes = match now {
                Some(content) => engine.read_content(content).await?.ok_or(Failed)?,
                None => Vec::new(),
            };
            let mut settled = if at.as_str() == CHANGELOG {
                let added: Vec<String> = entries(&known.ours)
                    .into_iter()
                    .filter(|entry| !entries(&known.base).contains(entry))
                    .collect();
                let rest = head_bytes
                    .strip_prefix(CHANGELOG_HEADER.as_bytes())
                    .unwrap_or(&head_bytes);
                let mut text = CHANGELOG_HEADER.to_owned();
                for entry in added {
                    text.push_str(&entry);
                    text.push('\n');
                }
                [text.as_bytes(), rest].concat()
            } else {
                settle_lines(&known.base, &known.ours, &head_bytes)
            };
            if at.as_str() == TOOLS && settled == head_bytes {
                // Nothing of the stack's is left in the file: a tool beside it bumped, so
                // that the land changes the file, and the server learns from it.
                let (base_lines, ours_lines) = (lines_of(&known.base), lines_of(&known.ours));
                let tool = (0..TOOL_LINES)
                    .find(|&tool| {
                        base_lines.get(tool_line(tool)) != ours_lines.get(tool_line(tool))
                    })
                    .unwrap_or(0);
                // Never the codemods' line: the first tool's clash moves the second, the
                // others each other.
                let next = if tool == 0 { 1 } else { TOOL_LINES - tool };
                let mut lines = lines_of(&settled);
                if let Some(line) = lines.get_mut(tool_line(next)) {
                    *line = tool_changed(next, line, false);
                }
                settled = joined(&lines);
            }
            if settled == head_bytes {
                continue;
            }
            let line = known
                .line
                .filter(|&line| line_of(&settled, line) != line_of(&head_bytes, line));
            settled_shared.insert(
                at.clone(),
                SharedFile {
                    base: head_bytes,
                    ours: settled.clone(),
                    line,
                },
            );
            settled
        } else {
            format!("{by} {at}\n").into_bytes()
        };
        changes.insert(
            at.clone(),
            FileChange::Change {
                content: ContentId::of(&written),
                size: written.len() as u64,
                kind: FileKind::Regular,
                copy_from: None,
            },
        );
        contents.push(written);
    }
    if changes.is_empty() {
        return Err(Failed);
    }
    let skew = lock(shared).agents[agent].skew.unwrap_or(0);
    let millis = i64::try_from(
        with.env
            .now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap()
        + skew;
    let mut changeset = Changeset::new(
        Person {
            name: format!("agent {agent}"),
            email: format!("a{agent}@example.com"),
        },
        Timestamp {
            millis,
            offset_minutes: 0,
        },
    );
    changeset.parents = vec![head];
    changeset.message = format!("{by}: settled");
    let mut id_bytes = [0; ChangeId::LEN];
    lock_rng(with.rng).fill(&mut id_bytes);
    let change_id = ChangeId::from_bytes(id_bytes);
    changeset.change_id = Some(change_id);
    let made_changes = changes
        .iter()
        .map(|(path, change)| {
            let content = match change {
                FileChange::Change { content, .. } => Some(*content),
                FileChange::Delete => None,
                FileChange::Conflict { .. } => panic!("an agent writes no conflict"),
            };
            (path.clone(), content)
        })
        .collect();
    changeset.file_changes = FileChanges::Inline(changes);
    let bytes = changeset.to_bytes();
    let id = ChangesetId::from_hash(ObjectType::Changeset.hash(&bytes));
    engine.put_contents(contents).await?;
    {
        let mut record = lock(shared);
        record.made.insert(
            id,
            Made {
                changes: made_changes,
                shared: settled_shared,
                change_id,
            },
        );
        record.stacks.insert(
            id,
            Stack {
                agent,
                workspace: name.clone(),
                base: head,
                ids: vec![id],
                meant: Meant::Land,
            },
        );
    }
    let version = engine.workspace(&name).await?.ok_or(Failed)?.version;
    let created = engine
        .create_changesets(&name, vec![bytes], version)
        .await?;
    let mut record = lock(shared);
    record.stats.settled += 1;
    record.agents[agent].landing = Some(Landing {
        request: request(name, created.version, false),
        top: id,
    });
    Ok(())
}

/// A codemod: a stack on the ref's first changeset that changes the first tool's line, as
/// every codemod does, bumped by an agent of even number, pinned by one of odd number; and
/// a workspace of its own there. Only the codemods change that line, so that the clash of a
/// bump and a pin from the first changeset is met again and again, the same: the first
/// refused settles it as an agent does, keeping the ref's line, the server learns it, and
/// the codemods after are settled by it (step `known`).
async fn codemod<M: MetaBackend>(
    agent: usize,
    engine: &Eng<M>,
    record: &Shared,
    rng: &Mutex<SimRng>,
    serial: u64,
    skew: i64,
) -> Result<(), Failed> {
    let base = lock(record).base.ok_or(Failed)?;
    let name = {
        let mut record = lock(record);
        let state = &mut record.agents[agent];
        state.made_workspaces += 1;
        WorkspaceName::new(format!("a{agent}.{}", state.made_workspaces)).unwrap()
    };
    let info = engine.make_workspace(&name, Some(base), None).await?;
    let engine = &engine.in_workspace(&name);
    lock(record).agents[agent].workspace = Some(name.clone());
    let at = path(TOOLS);
    let Some(Entry::File { content, .. }) = engine.entry(base, &at).await? else {
        return Err(Failed);
    };
    let before = engine.read_content(content).await?.ok_or(Failed)?;
    let mut lines = lines_of(&before);
    if let Some(line) = lines.get_mut(tool_line(0)) {
        *line = tool_changed(0, line, agent % 2 == 1);
    }
    let ours = joined(&lines);
    let mut changeset = Changeset::new(
        Person {
            name: format!("agent {agent}"),
            email: format!("a{agent}@example.com"),
        },
        Timestamp {
            millis: i64::try_from(serial).unwrap() + skew,
            offset_minutes: 0,
        },
    );
    changeset.parents = vec![base];
    changeset.message = format!("a{agent}.{serial}: a codemod");
    let mut id_bytes = [0; ChangeId::LEN];
    lock_rng(rng).fill(&mut id_bytes);
    let change_id = ChangeId::from_bytes(id_bytes);
    changeset.change_id = Some(change_id);
    changeset.file_changes = FileChanges::Inline(BTreeMap::from([(
        at.clone(),
        FileChange::Change {
            content: ContentId::of(&ours),
            size: ours.len() as u64,
            kind: FileKind::Regular,
            copy_from: None,
        },
    )]));
    let bytes = changeset.to_bytes();
    let id = ChangesetId::from_hash(ObjectType::Changeset.hash(&bytes));
    engine.put_contents(vec![ours.clone()]).await?;
    {
        let mut record = lock(record);
        record.stats.codemods += 1;
        record.made.insert(
            id,
            Made {
                changes: BTreeMap::from([(at.clone(), Some(ContentId::of(&ours)))]),
                shared: BTreeMap::from([(
                    at,
                    SharedFile {
                        base: before,
                        ours,
                        line: None,
                    },
                )]),
                change_id,
            },
        );
        record.stacks.insert(
            id,
            Stack {
                agent,
                workspace: name.clone(),
                base,
                ids: vec![id],
                meant: Meant::Land,
            },
        );
    }
    let created = engine
        .create_changesets(&name, vec![bytes], info.version)
        .await?;
    lock(record).agents[agent].landing = Some(Landing {
        request: request(name, created.version, false),
        top: id,
    });
    Ok(())
}
