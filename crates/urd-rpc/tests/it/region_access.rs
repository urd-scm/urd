//! The regions over the wire, on a server that checks tokens and whose repository acts for
//! each caller: the service of regions, `Set`, `Remove` and `Log` an admin's; and the
//! contents of a region read and written by its people alone, through the service of
//! objects and the repository's own calls, an admin not in the region denied as anyone.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use common::{MemEngine, Server, changeset, content, encoded, path, run, write};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use urd_auth::{Grant, Op, Repos, RootKey, Verifier};
use urd_engine::state::{CopyJob, region_copy_key, withdrawn_key};
use urd_engine::{
    ChangesetRefusal, CopyProgress, Engine, Error, Refusal, Region, RegionRefusal, RegionState,
    RepoApi, Transport, TransportKind, WorkspaceName,
};
use urd_env::{Env, Net, RealEnv};
use urd_meta::{MemMeta, MetaBackend as _, Txn, Write};
use urd_rpc::{Guard, ObjectStore, ObjectsError, RemoteClient, Resolve, ServiceOptions};
use urd_store::{MemObjects, Namespace, ObjectBackend as _, RegionId};
use urd_types::Hash;
use urd_types::changeset::FileChange;
use urd_types::frame::{self, Codec, Frame};
use urd_types::id::{ChangesetId, ContentId, TreeId};
use urd_types::object::ObjectType;

fn id(text: &str) -> RegionId {
    RegionId::new(text).unwrap()
}

fn ns(text: &str) -> Namespace {
    Namespace::Region(id(text))
}

/// The repository `mono`, served to each caller as an engine that acts for them and checks
/// their access to its regions, as the daemon serves it.
struct Acting {
    engine: Arc<MemEngine<RealEnv>>,
    objects: MemObjects,
}

impl Resolve for Acting {
    type Repo = MemEngine<RealEnv>;

    fn resolve(&self, name: &str) -> Option<Arc<Self::Repo>> {
        (name == "mono").then(|| Arc::clone(&self.engine))
    }

    fn resolve_for(&self, name: &str, extensions: &http::Extensions) -> Option<Arc<Self::Repo>> {
        let engine = self.resolve(name)?;
        Some(match extensions.get::<urd_auth::Caller>() {
            Some(caller) => Arc::new((*engine).clone().checked_for(caller.user.clone())),
            None => engine,
        })
    }

    fn objects(&self, name: &str) -> Option<ObjectStore> {
        (name == "mono").then(|| ObjectStore::new(self.objects.clone()))
    }
}

/// A server of `mono` that checks the tokens of its key, with the regions `hr` over
/// `people` (read by ada, written by grace) and `pay` over `people/pay` (read and written
/// by grace and paul), and a first changeset with a file in each and a public one.
struct Checked {
    env: RealEnv,
    key: RootKey,
    engine: Arc<MemEngine<RealEnv>>,
    /// The store of objects of its repository.
    objects: MemObjects,
    /// The metadata store of its repository.
    meta: MemMeta,
    head: ChangesetId,
    /// The version of the default workspace, at `head`.
    version: u64,
    root: TreeId,
    server: Server,
}

/// The files of the first changeset, by path: the bytes of each.
fn files() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("README", content(1)),
        ("people/ada.txt", content(2)),
        ("people/pay/2026.csv", content(3)),
    ]
}

/// The id of the contents of the file `file` of [`files`].
fn of(file: &str) -> Hash {
    let (_, bytes) = files().into_iter().find(|(f, _)| *f == file).unwrap();
    ContentId::of(&bytes).hash()
}

fn hr() -> Region {
    Region::new(id("hr"), path("people"))
        .reading(["ada"])
        .writing(["grace"])
}

fn pay() -> Region {
    Region::new(id("pay"), path("people/pay")).writing(["grace", "paul"])
}

impl Checked {
    async fn start() -> Self {
        let env = RealEnv::new();
        let key = RootKey::generate(&env).unwrap();
        let verifier = Arc::new(Verifier::new(key.public()));
        let objects = MemObjects::new();
        let meta = MemMeta::new();
        let (engine, _) = Engine::init(env.clone(), objects.clone(), meta.clone())
            .await
            .unwrap();
        engine.set_region(&hr()).await.unwrap();
        engine.set_region(&pay()).await.unwrap();
        let regions = engine.regions().await.unwrap();
        let mut changes: BTreeMap<_, FileChange> = BTreeMap::new();
        for (file, bytes) in files() {
            let ns = regions.namespace_of(&path(file));
            engine
                .put_contents_in(&ns, vec![bytes.clone()])
                .await
                .unwrap();
            changes.insert(path(file), write(&bytes));
        }
        let (bytes, head) = encoded(&changeset(&[], changes, 1_767_225_600_000));
        let created = engine
            .create_changesets(&WorkspaceName::default_workspace(), vec![bytes], 1)
            .await
            .unwrap();
        let root = engine.root_tree(head).await.unwrap();
        let engine = Arc::new(engine);
        let options = ServiceOptions::default().with_interceptor(Arc::new(Guard::repositories(
            env.clone(),
            Arc::clone(&verifier),
        )));
        let acting = Acting {
            engine: Arc::clone(&engine),
            objects: objects.clone(),
        };
        let server = Server::with_router(&env, urd_rpc::router_with(acting, &options)).await;
        Self {
            env,
            key,
            engine,
            objects,
            meta,
            head,
            version: created.version,
            root,
            server,
        }
    }

    /// A client of `mono` with a token of `user` that allows `op`.
    fn client(&self, user: &str, op: Op) -> RemoteClient {
        let token = self
            .key
            .mint(
                &self.env,
                &Grant {
                    user: user.to_owned(),
                    repos: Repos::One("mono".to_owned()),
                    op,
                    expires: self.env.now() + Duration::from_hours(1),
                },
            )
            .unwrap();
        self.server.client(&self.env, "mono").with_token(&token)
    }
}

/// The refusal of a call of a repository.
fn refused<T: std::fmt::Debug>(result: Result<T, Error>) -> Refusal {
    match result {
        Err(Error::Refused(refusal)) => refusal,
        other => panic!("not a refusal: {other:?}"),
    }
}

/// The refusal in the failure of a call of the service of objects.
fn objects_refused<T: std::fmt::Debug>(result: Result<T, ObjectsError>) -> Refusal {
    match result {
        Err(ObjectsError::Remote(error)) => refused::<()>(Err(error)),
        other => panic!("not a refusal: {other:?}"),
    }
}

/// The parts of the answer of a call of the service of objects, read to its end; or its
/// failure, before the answer or on its way.
async fn read(
    answer: Result<urd_rpc::Answer, ObjectsError>,
) -> Result<Vec<urd_rpc::Part>, ObjectsError> {
    let mut answer = answer?;
    let mut parts = Vec::new();
    while let Some(part) = answer.next().await? {
        parts.push(part);
    }
    Ok(parts)
}

/// The frame of `bytes` as an object of type `ty`, not compressed.
fn framed(ty: ObjectType, bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    frame::encode(
        &Frame {
            id: ty.hash(bytes),
            tag: ty.tag(),
            codec: Codec::None,
            raw_len: u32::try_from(bytes.len()).unwrap(),
            payload: bytes,
        },
        &mut out,
    )
    .unwrap();
    out
}

/// The refusal of a read of a region by one who does not read it.
fn not_reader(region: &str) -> Refusal {
    Refusal::NotReader { region: id(region) }
}

/// The kind of the failure of a call that failed on its way.
fn kind<T: std::fmt::Debug>(result: Result<T, Error>) -> TransportKind {
    match result {
        Err(Error::Transport(Transport { kind, .. })) => kind,
        other => panic!("not a failure on the way: {other:?}"),
    }
}

/// The status and the code of the answer to a Connect call in JSON of `method` of
/// `service` on `mono`, of the message `body`, with a token of `user` that allows `op`.
async fn code_of(
    checked: &Checked,
    service: &str,
    method: &str,
    body: &serde_json::Value,
    user: &str,
    op: Op,
) -> (u16, String) {
    let token = checked
        .key
        .mint(
            &checked.env,
            &Grant {
                user: user.to_owned(),
                repos: Repos::One("mono".to_owned()),
                op,
                expires: checked.env.now() + Duration::from_hours(1),
            },
        )
        .unwrap();
    let body = body.to_string();
    let head = format!(
        "POST /mono/{service}/{method} HTTP/1.1\r\nHost: localhost\r\n\
         Content-Type: application/json\r\nConnect-Protocol-Version: 1\r\n\
         Authorization: Bearer {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        token.as_str(),
        body.len()
    );
    let mut stream = checked
        .env
        .net()
        .connect("127.0.0.1", checked.server.port)
        .await
        .unwrap();
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.write_all(body.as_bytes()).await.unwrap();
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer).await.unwrap();
    let answer = String::from_utf8(answer).unwrap();
    let (head, body) = answer.split_once("\r\n\r\n").unwrap();
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    // The body comes in chunks: its message is from its first brace to its last.
    let message = &body[body.find('{').unwrap_or(0)..=body.rfind('}').unwrap_or(0)];
    let body: serde_json::Value = serde_json::from_str(message)
        .unwrap_or_else(|_| panic!("not an answer in JSON: {head}\n\n{body}"));
    (status, body["code"].as_str().unwrap_or_default().to_owned())
}

#[test]
fn a_denial_is_permission_denied_and_a_refused_change_of_a_region_a_failed_precondition() {
    run(async {
        let checked = Checked::start().await;
        let has = serde_json::json!({ "ids": [BASE64.encode(of("people/ada.txt").as_bytes())], "region": "hr" });
        let objects = urd_proto::OBJECTS_SERVICE;
        assert_eq!(
            code_of(&checked, objects, "Has", &has, "bob", Op::Read).await,
            (403, "permission_denied".to_owned())
        );
        assert_eq!(
            code_of(&checked, objects, "Has", &has, "ada", Op::Read)
                .await
                .0,
            200
        );
        let regions = urd_proto::REGIONS_SERVICE;
        let set = |folder: &str, user: &str| serde_json::json!({ "region": { "id": "docs", "folder": folder, "readers": [user] } });
        assert_eq!(
            code_of(
                &checked,
                regions,
                "Set",
                &set("people", "ada"),
                "root",
                Op::Admin
            )
            .await,
            (400, "failed_precondition".to_owned())
        );
        assert_eq!(
            code_of(
                &checked,
                regions,
                "Set",
                &set("docs", "a,b"),
                "root",
                Op::Admin
            )
            .await,
            (400, "invalid_argument".to_owned())
        );
        let unknown = serde_json::json!({ "id": "nowhere" });
        assert_eq!(
            code_of(&checked, regions, "Remove", &unknown, "root", Op::Admin).await,
            (404, "not_found".to_owned())
        );
        checked.server.stop().await;
    });
}

#[test]
fn the_regions_are_managed_over_the_wire_by_an_admin_and_listed_by_any_reader() {
    run(async {
        let checked = Checked::start().await;
        let admin = checked.client("root", Op::Admin);
        let writer = checked.client("grace", Op::Write);
        let reader = checked.client("bob", Op::Read);

        // The map is read by any reader, as the repository holds it.
        let map = reader.regions().await.unwrap();
        assert_eq!(map, checked.engine.regions().await.unwrap());
        assert_eq!(
            reader.region(&id("hr")).await.unwrap(),
            Some(hr().normalized())
        );
        assert_eq!(reader.region(&id("ops")).await.unwrap(), None);

        // Changing it, and its log, are an admin's.
        let ops = Region::new(id("ops"), path("deploy")).writing(["olga"]);
        assert_eq!(kind(writer.set_region(&ops).await), TransportKind::Denied);
        assert_eq!(
            kind(writer.remove_region(&id("hr")).await),
            TransportKind::Denied
        );
        assert_eq!(
            kind(writer.region_log(None, None, 10).await),
            TransportKind::Denied
        );
        assert_eq!(checked.engine.regions().await.unwrap(), map);
        let set = admin.set_region(&ops).await.unwrap();
        assert_eq!(set, ops.clone().normalized());
        assert_eq!(reader.region(&id("ops")).await.unwrap(), Some(set.clone()));

        // A refusal of the repository reaches the client as it is.
        let taken = Region::new(id("ops2"), path("deploy"));
        assert_eq!(
            refused(admin.set_region(&taken).await),
            Refusal::Region {
                region: id("ops2"),
                why: RegionRefusal::FolderTaken { other: id("ops") },
            }
        );
        // Over a path with a file in history, it copies the history first, as it says.
        let docs = admin
            .set_region(&Region::new(id("docs"), path("README")))
            .await
            .unwrap();
        assert_eq!(docs.state, RegionState::Copying(CopyProgress::default()));
        assert_eq!(reader.region(&id("docs")).await.unwrap(), Some(docs));
        checked.engine.copy_regions().await.unwrap();
        assert_eq!(
            reader.region(&id("docs")).await.unwrap().unwrap().state,
            RegionState::Active
        );
        admin.remove_region(&id("docs")).await.unwrap();
        assert!(matches!(
            refused(
                admin
                    .set_region(&Region::new(id("bad"), path("bad")).reading(["a,b"]))
                    .await
            ),
            Refusal::Region {
                why: RegionRefusal::BadUser { .. },
                ..
            }
        ));

        admin.remove_region(&id("ops")).await.unwrap();
        assert_eq!(reader.region(&id("ops")).await.unwrap(), None);

        // Every change logged with the user of the token that made it.
        let log = admin.region_log(None, None, 10).await.unwrap();
        let changes: Vec<_> = log
            .changes
            .iter()
            .map(|change| {
                (
                    change.region.as_str(),
                    change.by.as_deref(),
                    change.before.is_some(),
                    change.after.is_some(),
                )
            })
            .collect();
        assert_eq!(
            changes,
            [
                ("hr", None, false, true),
                ("pay", None, false, true),
                ("ops", Some("root"), false, true),
                ("docs", Some("root"), false, true),
                ("docs", None, true, true),
                ("docs", Some("root"), true, false),
                ("ops", Some("root"), true, false),
            ]
        );
        assert_eq!(
            admin.region_log(None, None, 10).await.unwrap(),
            checked.engine.region_log(None, None, 10).await.unwrap()
        );
        // A page that ends before the last change says so.
        let short = admin.region_log(None, None, 2).await.unwrap();
        assert!(short.more && short == checked.engine.region_log(None, None, 2).await.unwrap());
        let page = admin
            .region_log(Some(&id("ops")), Some(log.changes[2].sequence), 10)
            .await
            .unwrap();
        assert_eq!(page.changes, log.changes[6..]);
        checked.server.stop().await;
    });
}

#[test]
fn a_caller_is_told_by_the_server_which_regions_it_reads_and_writes() {
    run(async {
        let checked = Checked::start().await;
        let ids = |regions: &[&str]| regions.iter().map(|text| id(text)).collect::<Vec<_>>();
        let told = |user: &str, op: Op| {
            let client = checked.client(user, op);
            async move {
                let access = client.region_access().await.unwrap();
                (
                    access.reads.iter().cloned().collect::<Vec<_>>(),
                    access.writes.iter().cloned().collect::<Vec<_>>(),
                    access.map,
                )
            }
        };
        // grace writes both; ada reads `hr` alone; paul writes `pay` but reads nothing of
        // `hr` around it; an admin is no one to a region. The map is the same for all.
        let (reads, writes, map) = told("grace", Op::Write).await;
        assert_eq!((reads, writes), (ids(&["hr", "pay"]), ids(&["hr", "pay"])));
        assert_eq!(map, checked.engine.regions().await.unwrap());
        let (reads, writes, _) = told("ada", Op::Read).await;
        assert_eq!((reads, writes), (ids(&["hr"]), ids(&[])));
        let (reads, writes, _) = told("paul", Op::Write).await;
        assert_eq!((reads, writes), (ids(&[]), ids(&[])));
        let (reads, writes, _) = told("root", Op::Admin).await;
        assert_eq!((reads, writes), (ids(&[]), ids(&[])));
        // The plain list of the map says the same regions.
        let reader = checked.client("bob", Op::Read);
        assert_eq!(reader.regions().await.unwrap(), map);
        checked.server.stop().await;
    });
}

#[test]
fn the_contents_of_a_region_are_read_over_the_wire_by_its_readers_alone() {
    run(async {
        let checked = Checked::start().await;
        let (ada, bob, paul, root) = (
            checked.client("ada", Op::Read),
            checked.client("bob", Op::Read),
            checked.client("paul", Op::Read),
            checked.client("root", Op::Admin),
        );
        let secret = of("people/ada.txt");
        let wage = of("people/pay/2026.csv");

        // A reader of `hr` reads it, through the objects and the repository's calls.
        assert_eq!(
            ada.objects().has_in(&ns("hr"), &[secret]).await.unwrap(),
            [true]
        );
        let parts = read(ada.objects().get_in(&ns("hr"), &[secret]).await)
            .await
            .unwrap();
        assert_eq!(parts[0].objects[0].id, secret);
        assert_eq!(
            ada.read_content_in(&ns("hr"), ContentId::of(&content(2)))
                .await
                .unwrap(),
            Some(content(2))
        );

        // Anyone else is denied, an admin not in the region as anyone; and the denial
        // says nothing of what the region holds.
        for client in [&bob, &root] {
            assert_eq!(
                objects_refused(client.objects().has_in(&ns("hr"), &[secret]).await),
                not_reader("hr")
            );
            assert_eq!(
                objects_refused(read(client.objects().get_in(&ns("hr"), &[secret]).await).await),
                not_reader("hr")
            );
            assert_eq!(
                objects_refused(
                    read(
                        client
                            .objects()
                            .expand_in(checked.root, None, Some(1 << 20), &[id("hr")])
                            .await
                    )
                    .await
                ),
                not_reader("hr")
            );
            assert_eq!(
                refused(
                    client
                        .read_content_in(&ns("hr"), ContentId::of(&content(2)))
                        .await
                ),
                not_reader("hr")
            );
        }

        // Nested regions intersect: paul reads `pay` but not `hr` around it.
        assert_eq!(
            objects_refused(paul.objects().has_in(&ns("pay"), &[wage]).await),
            not_reader("hr")
        );
        // A public call never gives a region's contents: they are missing there.
        assert_eq!(
            bob.objects().has(&[secret, wage]).await.unwrap(),
            [false, false]
        );
        assert_eq!(bob.objects().has(&[of("README")]).await.unwrap(), [true]);
        checked.server.stop().await;
    });
}

#[test]
fn a_conflict_of_a_region_is_read_over_the_wire_by_its_readers_alone() {
    run(async {
        use urd_store::ObjectBackendExt as _;
        let checked = Checked::start().await;
        let file = |bytes: &[u8]| urd_types::tree::File {
            content: ContentId::of(bytes),
            size: bytes.len() as u64,
            kind: urd_types::changeset::FileKind::Regular,
        };
        let conflict = urd_types::conflict::Conflict::new(
            urd_types::conflict::Kind::AddedTwice,
            None,
            Some(file(b"ours\n")),
            Some(file(b"theirs\n")),
        );
        let id = checked
            .objects
            .put_object_in(&ns("hr"), &conflict)
            .await
            .unwrap();
        let (ada, bob, root) = (
            checked.client("ada", Op::Read),
            checked.client("bob", Op::Read),
            checked.client("root", Op::Admin),
        );
        assert_eq!(
            ada.read_conflict_in(&ns("hr"), id).await.unwrap(),
            Some(conflict)
        );
        // Not in the public namespace, whoever asks.
        assert_eq!(
            ada.read_conflict_in(&Namespace::Public, id).await.unwrap(),
            None
        );
        for client in [&bob, &root] {
            assert_eq!(
                refused(client.read_conflict_in(&ns("hr"), id).await),
                not_reader("hr")
            );
        }
        checked.server.stop().await;
    });
}

#[test]
fn a_fetch_asks_each_content_in_its_namespace_and_withholds_the_regions_not_read() {
    run(async {
        let checked = Checked::start().await;
        let (secret, wage, readme) = (
            of("people/ada.txt"),
            of("people/pay/2026.csv"),
            of("README"),
        );
        for trees in [urd_rpc::Trees::Expand, urd_rpc::Trees::Levels] {
            // ada reads `hr`, not `pay` inside it: the wage is withheld, not missing.
            let ada = checked.client("ada", Op::Read);
            let access = ada.region_access().await.unwrap();
            let store = MemObjects::new();
            let progress = urd_rpc::FetchProgress::default();
            let fetched = ada
                .objects()
                .fetch_with_regions(checked.root, &store, trees, &access, &progress)
                .await
                .unwrap();
            assert_eq!((fetched.contents, fetched.withheld), (2, 1), "{trees:?}");
            assert!(store.has_in(&ns("hr"), secret).await.unwrap());
            assert!(!store.has(secret).await.unwrap());
            assert!(store.has(readme).await.unwrap());
            assert!(!store.has_in(&ns("pay"), wage).await.unwrap());
            assert!(!store.has(wage).await.unwrap());
            // Again: nothing left to fetch.
            let again = ada
                .objects()
                .fetch_with_regions(checked.root, &store, trees, &access, &progress)
                .await
                .unwrap();
            assert_eq!((again.contents, again.withheld), (0, 1), "{trees:?}");

            // grace reads both: every content, each in its namespace.
            let grace = checked.client("grace", Op::Read);
            let access = grace.region_access().await.unwrap();
            let store = MemObjects::new();
            let fetched = grace
                .objects()
                .fetch_with_regions(checked.root, &store, trees, &access, &progress)
                .await
                .unwrap();
            assert_eq!((fetched.contents, fetched.withheld), (3, 0), "{trees:?}");
            assert!(store.has_in(&ns("pay"), wage).await.unwrap());

            // Told it reads a region the server says it does not, a fetch is denied.
            let bob = checked.client("bob", Op::Read);
            let mut claimed = bob.region_access().await.unwrap();
            claimed.reads.insert(id("hr"));
            let refused = bob
                .objects()
                .fetch_with_regions(checked.root, &MemObjects::new(), trees, &claimed, &progress)
                .await;
            assert_eq!(objects_refused(refused), not_reader("hr"));
            // And a fetch that knows no region asks every content in public: those of the
            // regions are missing there.
            let plain = bob
                .objects()
                .fetch(checked.root, &MemObjects::new(), trees)
                .await;
            assert!(
                matches!(&plain, Err(ObjectsError::Missing(ids)) if ids.len() == 2),
                "{plain:?}"
            );
        }
        checked.server.stop().await;
    });
}

#[test]
fn a_fetch_through_a_region_copying_its_history_is_as_through_an_active_one() {
    run(async {
        let checked = Checked::start().await;
        // `wiki` has history: a file, in public.
        checked.engine.put_contents(vec![content(5)]).await.unwrap();
        let changes = [(path("wiki/guide.md"), write(&content(5)))]
            .into_iter()
            .collect();
        let (bytes, head) = encoded(&changeset(&[checked.head], changes, 1_767_225_600_001));
        checked
            .engine
            .create_changesets(
                &WorkspaceName::default_workspace(),
                vec![bytes],
                checked.version,
            )
            .await
            .unwrap();
        let root = checked.engine.root_tree(head).await.unwrap();
        let guide = ContentId::of(&content(5)).hash();
        let wiki = Region::new(id("wiki"), path("wiki")).reading(["ada"]);
        let admin = checked.client("root", Op::Admin);
        assert!(admin.set_region(&wiki).await.unwrap().state.is_copying());

        for trees in [urd_rpc::Trees::Expand, urd_rpc::Trees::Levels] {
            // Its reader is told so, and gets its file in its namespace, from where it is
            // copied from: the wage of `pay`, which she doesn't read, is withheld.
            let ada = checked.client("ada", Op::Read);
            let access = ada.region_access().await.unwrap();
            assert!(access.reads.contains(&id("wiki")), "{trees:?}");
            assert!(access.hidden().iter().all(|region| region.id != id("wiki")));
            let store = MemObjects::new();
            let progress = urd_rpc::FetchProgress::default();
            let fetched = ada
                .objects()
                .fetch_with_regions(root, &store, trees, &access, &progress)
                .await
                .unwrap();
            assert_eq!((fetched.contents, fetched.withheld), (3, 1), "{trees:?}");
            assert!(store.has_in(&ns("wiki"), guide).await.unwrap());
            assert!(!store.has(guide).await.unwrap());

            // Anyone else is told it is not theirs, leaves its folder out, and gets nothing
            // of it: withheld, as the contents of an active region.
            let bob = checked.client("bob", Op::Read);
            let access = bob.region_access().await.unwrap();
            assert!(!access.reads.contains(&id("wiki")), "{trees:?}");
            assert!(access.hidden().iter().any(|region| region.id == id("wiki")));
            let store = MemObjects::new();
            let fetched = bob
                .objects()
                .fetch_with_regions(root, &store, trees, &access, &progress)
                .await
                .unwrap();
            assert_eq!((fetched.contents, fetched.withheld), (1, 3), "{trees:?}");
            assert!(!store.has(guide).await.unwrap());
            assert!(!store.has_in(&ns("wiki"), guide).await.unwrap());
        }
        checked.server.stop().await;
    });
}

#[test]
fn the_contents_of_a_region_are_written_over_the_wire_by_its_writers_alone() {
    run(async {
        let checked = Checked::start().await;
        let (ada, grace, root) = (
            checked.client("ada", Op::Write),
            checked.client("grace", Op::Write),
            checked.client("root", Op::Admin),
        );
        let new = content(9);
        let frame = framed(ObjectType::Content, &new);
        let chunk = b"a chunk of a large file".to_vec();
        let chunk_frame = framed(ObjectType::Chunk, &chunk);

        // A reader who does not write it, or an admin not in it, puts nothing there.
        for client in [&ada, &root] {
            assert_eq!(
                objects_refused(
                    client
                        .objects()
                        .put_in(&ns("hr"), vec![frame.clone()])
                        .await
                ),
                Refusal::NotWriter { region: id("hr") }
            );
            assert_eq!(
                objects_refused(
                    client
                        .objects()
                        .put_in(&ns("hr"), vec![chunk_frame.clone()])
                        .await
                ),
                Refusal::NotWriter { region: id("hr") }
            );
            assert_eq!(
                refused(client.put_contents_in(&ns("hr"), vec![new.clone()]).await),
                Refusal::NotWriter { region: id("hr") }
            );
        }
        assert!(
            !checked
                .engine
                .has_contents_in(&ns("hr"), &[ContentId::of(&new)])
                .await
                .unwrap()[0]
        );
        assert_eq!(
            grace
                .objects()
                .has_in(&ns("hr"), &[ObjectType::Chunk.hash(&chunk)])
                .await
                .unwrap(),
            [false]
        );

        // A changeset that changes a path of a region needs a writer of it.
        let (bytes, _) = encoded(&changeset(
            &[checked.head],
            BTreeMap::from([(path("people/ada.txt"), FileChange::Delete)]),
            1_767_225_600_001,
        ));
        let workspace = WorkspaceName::default_workspace();
        match refused(
            ada.create_changesets(&workspace, vec![bytes.clone()], checked.version)
                .await,
        ) {
            Refusal::Changeset { why, .. } => assert_eq!(
                *why,
                ChangesetRefusal::NotWriter {
                    path: path("people/ada.txt"),
                    region: id("hr"),
                }
            ),
            other => panic!("{other:?}"),
        }

        // Its writer puts there and changes it.
        grace
            .objects()
            .put_in(&ns("hr"), vec![frame])
            .await
            .unwrap();
        assert!(
            checked
                .engine
                .has_contents_in(&ns("hr"), &[ContentId::of(&new)])
                .await
                .unwrap()[0]
        );
        grace
            .create_changesets(&workspace, vec![bytes], checked.version)
            .await
            .unwrap();
        checked.server.stop().await;
    });
}

/// The contents a part of an answer gives, by id, and those it names missing.
fn given(parts: &[urd_rpc::Part]) -> (Vec<Hash>, Vec<Hash>) {
    let mut objects = Vec::new();
    let mut missing = Vec::new();
    for part in parts {
        objects.extend(part.objects.iter().map(|object| object.id));
        missing.extend(part.missing.iter().copied());
    }
    (objects, missing)
}

#[test]
fn a_region_over_a_folder_with_history_serves_it_to_its_readers_then_withdraws_its_public_copies() {
    run(async {
        let checked = Checked::start().await;
        // `wiki` has history: two versions of a file, and the bytes of `README`.
        let mut version = checked.version;
        let mut head = checked.head;
        for (number, n) in [(1, 5), (2, 6)] {
            checked
                .engine
                .put_contents(vec![content(n), content(1)])
                .await
                .unwrap();
            let changes = [("wiki/guide.md", n), ("wiki/readme", 1)]
                .into_iter()
                .map(|(file, n)| (path(file), write(&content(n))))
                .collect();
            let (bytes, next) = encoded(&changeset(&[head], changes, 1_767_225_600_000 + number));
            version = checked
                .engine
                .create_changesets(&WorkspaceName::default_workspace(), vec![bytes], version)
                .await
                .unwrap()
                .version;
            head = next;
        }
        let old_root = checked.engine.root_tree(head).await.unwrap();
        let (old, new, readme) = (
            ContentId::of(&content(5)).hash(),
            ContentId::of(&content(6)).hash(),
            of("README"),
        );
        let (ada, bob, root) = (
            checked.client("ada", Op::Read),
            checked.client("bob", Op::Read),
            checked.client("root", Op::Admin),
        );
        let wiki = Region::new(id("wiki"), path("wiki")).reading(["ada"]);
        assert!(root.set_region(&wiki).await.unwrap().state.is_copying());

        // While it copies: its reader gets every version through it, from where it was;
        // anyone else is denied, and the public copies are not withdrawn yet.
        assert_eq!(
            ada.objects()
                .has_in(&ns("wiki"), &[old, new, readme])
                .await
                .unwrap(),
            [true, true, true]
        );
        let parts = read(ada.objects().get_in(&ns("wiki"), &[old, new]).await)
            .await
            .unwrap();
        assert_eq!(given(&parts), (vec![old, new], vec![]));
        assert!(parts.iter().all(|part| part.namespace == ns("wiki")));
        let parts = read(
            ada.objects()
                .expand_in(old_root, None, Some(1 << 20), &[id("wiki")])
                .await,
        )
        .await
        .unwrap();
        let (objects, missing) = given(&parts);
        assert!(
            objects.contains(&new) && !missing.contains(&new),
            "{missing:?}"
        );
        assert_eq!(
            objects_refused(read(bob.objects().get_in(&ns("wiki"), &[old]).await).await),
            not_reader("wiki")
        );
        assert_eq!(bob.objects().has(&[old, new]).await.unwrap(), [true, true]);
        // A tree node is never a region's.
        assert_eq!(
            ada.objects()
                .has_in(&ns("wiki"), &[old_root.hash()])
                .await
                .unwrap(),
            [false]
        );

        // Active: the copies withdrawn are missing in public, whatever the call; the bytes
        // `README` holds are not withdrawn.
        assert_eq!(checked.engine.copy_regions().await.unwrap(), [id("wiki")]);
        assert_eq!(
            bob.objects().has(&[old, new, readme]).await.unwrap(),
            [false, false, true]
        );
        let parts = read(bob.objects().get(&[old, readme]).await).await.unwrap();
        assert_eq!(given(&parts), (vec![readme], vec![old]));
        let parts = read(bob.objects().expand(old_root, None, Some(1 << 20)).await)
            .await
            .unwrap();
        let (objects, _) = given(&parts);
        assert!(
            !objects.contains(&old) && !objects.contains(&new),
            "{objects:?}"
        );
        assert_eq!(
            bob.read_content(ContentId::of(&content(5))).await.unwrap(),
            None
        );
        // Its reader reads them through it.
        let parts = read(ada.objects().get_in(&ns("wiki"), &[old, new]).await)
            .await
            .unwrap();
        assert_eq!(given(&parts), (vec![old, new], vec![]));

        // Removed, every version is public again.
        root.remove_region(&id("wiki")).await.unwrap();
        assert_eq!(bob.objects().has(&[old, new]).await.unwrap(), [true, true]);
        checked.server.stop().await;
    });
}

#[test]
fn a_region_copying_its_history_says_how_far_it_is_and_serves_no_public_copy_withdrawn() {
    run(async {
        let checked = Checked::start().await;
        // `wiki` has history: a file, in public.
        checked.engine.put_contents(vec![content(5)]).await.unwrap();
        let changes = [(path("wiki/guide.md"), write(&content(5)))]
            .into_iter()
            .collect();
        let (bytes, head) = encoded(&changeset(&[checked.head], changes, 1_767_225_600_001));
        checked
            .engine
            .create_changesets(
                &WorkspaceName::default_workspace(),
                vec![bytes],
                checked.version,
            )
            .await
            .unwrap();
        let root = checked.engine.root_tree(head).await.unwrap();
        let guide = ContentId::of(&content(5));
        let admin = checked.client("root", Op::Admin);
        let wiki = Region::new(id("wiki"), path("wiki")).reading(["ada"]);
        assert!(admin.set_region(&wiki).await.unwrap().state.is_copying());
        let eng = Region::new(id("eng"), path("src"));
        assert_eq!(
            admin.set_region(&eng).await.unwrap().state,
            RegionState::Active
        );
        // Its copy is this far, its last step left; and `eng`, active, withdrew the public
        // copy of the bytes of its file, which the copy has not reached.
        let job = CopyJob {
            withdrawing: true,
            after: None,
            changesets: 1,
            known: 2,
            copied: 3,
        };
        let writes = vec![
            Write::Put(region_copy_key(&id("wiki")), job.encode()),
            Write::Put(withdrawn_key(guide), b"eng".to_vec()),
        ];
        checked
            .meta
            .txn(Txn::new(Vec::new(), writes))
            .await
            .unwrap();

        // Any reader is told how far it is, as the repository says it.
        let bob = checked.client("bob", Op::Read);
        let listed = bob.region(&id("wiki")).await.unwrap().unwrap();
        assert_eq!(listed.state, RegionState::Copying(job.progress()));
        assert_eq!(
            bob.regions().await.unwrap(),
            checked.engine.regions().await.unwrap()
        );

        // Its reader finds the file missing through it, whatever the call: the region does
        // not hold it yet, and where it copies from, it is withdrawn.
        let ada = checked.client("ada", Op::Read);
        let guide = guide.hash();
        assert_eq!(
            ada.objects().has_in(&ns("wiki"), &[guide]).await.unwrap(),
            [false]
        );
        let parts = read(ada.objects().get_in(&ns("wiki"), &[guide]).await)
            .await
            .unwrap();
        assert_eq!(given(&parts), (vec![], vec![guide]));
        let parts = read(
            ada.objects()
                .expand_in(root, None, Some(1 << 20), &[id("wiki")])
                .await,
        )
        .await
        .unwrap();
        let (objects, missing) = given(&parts);
        assert!(
            !objects.contains(&guide) && missing.contains(&guide),
            "{objects:?} {missing:?}"
        );
        assert_eq!(bob.objects().has(&[guide]).await.unwrap(), [false]);
        checked.server.stop().await;
    });
}
