//! The calls of a repository through the daemon are the server's: a read answers as the
//! server does, a write reaches the server and answers as it does; and what the daemon kept
//! of the answers, it serves again while the server is away, to a caller it trusts.

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::sync::Arc;

use urd_engine::{
    AttachSubject, AttachmentKind, AttachmentName, AttachmentRefusal, Engine, Error, RefName,
    Refusal, Region, RepoApi, SourceId, SourceName, Tag, WorkspaceName,
};
use urd_env::RealEnv;
use urd_meta::MemMeta;
use urd_store::{MemObjects, Namespace, RegionId};
use urd_types::Hash;
use urd_types::changeset::{FileChange, FileChanges};
use urd_types::id::ChangeId;
use urd_types::id::{ChangesetId, ContentId};

use crate::common::{Daemon, options};
use crate::rpc::{
    MemEngine, Scratch, Server, Stores, changeset, content, encoded, encoded_id, path, run, write,
};

fn hr_id() -> RegionId {
    RegionId::new("hr").unwrap()
}

fn hr() -> Namespace {
    Namespace::Region(hr_id())
}

/// The text of an answer, to compare it with another.
fn text<T: Debug>(answer: &T) -> String {
    format!("{answer:?}")
}

/// The id git gives a blob of `bytes`.
fn blob(bytes: &[u8]) -> urd_engine::Oid {
    urd_derive::ContentInfo::of(bytes).1.git.unwrap()
}

/// The repository `mono`, with the region `hr` over `people`, and a changeset at the head of
/// its default workspace that writes `README` (in public) and `people/ada.txt` (in `hr`);
/// served on the loopback without tokens, with a daemon in front of it.
struct Served {
    engine: Arc<MemEngine<RealEnv>>,
    server: Server,
    daemon: Daemon<RealEnv>,
    head: ChangesetId,
    _scratch: Scratch,
}

/// The bytes of `README`, and of `people/ada.txt`.
fn files() -> [(&'static str, Vec<u8>); 2] {
    [("README", content(1)), ("people/ada.txt", content(2))]
}

impl Served {
    async fn start() -> Self {
        let env = RealEnv::new();
        let objects = MemObjects::new();
        let (engine, _) = Engine::init(env.clone(), objects.clone(), MemMeta::new())
            .await
            .unwrap();
        engine
            .set_region(&Region::new(hr_id(), path("people")))
            .await
            .unwrap();
        let mut changes: BTreeMap<_, FileChange> = BTreeMap::new();
        for (file, bytes) in files() {
            let ns = if file.starts_with("people/") {
                hr()
            } else {
                Namespace::Public
            };
            engine
                .put_contents_in(&ns, vec![bytes.clone()])
                .await
                .unwrap();
            changes.insert(path(file), write(&bytes));
        }
        let (bytes, head) = encoded(&changeset(&[], changes, 1_767_225_600_000));
        let workspace = WorkspaceName::default_workspace();
        let version = engine.workspace(&workspace).await.unwrap().unwrap().version;
        engine
            .create_changesets(&workspace, vec![bytes], version)
            .await
            .unwrap();
        let engine = Arc::new(engine);
        let stores = Stores::new(vec![("mono", Arc::clone(&engine), objects)]);
        let server = Server::with_router(&env, urd_rpc::router(stores)).await;
        let scratch = Scratch::new();
        let daemon = Daemon::start(&env, &scratch.dir.join("node"), options()).await;
        Self {
            engine,
            server,
            daemon,
            head,
            _scratch: scratch,
        }
    }

    /// A client of `mono` through the daemon.
    fn through(&self) -> urd_rpc::RemoteClient {
        self.daemon.client(&self.server.url("mono"))
    }

    async fn stop(self) {
        self.daemon.stop().await;
        self.server.stop().await;
    }
}

#[test]
fn every_read_through_the_daemon_is_the_server_s_answer() {
    run(async {
        let served = Served::start().await;
        let (through, engine) = (served.through(), &*served.engine);
        let (public, secret) = (ContentId::of(&content(1)), ContentId::of(&content(2)));
        let absent = ContentId::of(&content(99));

        assert_eq!(
            through
                .has_contents_in(Namespace::PUBLIC, &[public, absent, secret])
                .await
                .unwrap(),
            [true, false, false]
        );
        assert_eq!(
            through
                .has_contents_in(&hr(), &[secret, public])
                .await
                .unwrap(),
            [true, false]
        );
        for (ns, held, bytes) in [
            (Namespace::Public, public, content(1)),
            (hr(), secret, content(2)),
        ] {
            let ids = [held, absent];
            let infos = through.content_infos_in(&ns, &ids).await.unwrap();
            assert!(infos[0].is_some() && infos[1].is_none(), "{infos:?}");
            assert_eq!(
                text(&infos),
                text(&engine.content_infos_in(&ns, &ids).await.unwrap())
            );
            let blobs = [blob(&bytes), blob(&content(99))];
            assert_eq!(
                through.contents_of_git_blobs_in(&ns, &blobs).await.unwrap(),
                [Some(held), None],
                "{ns}"
            );
        }

        let unknown = encoded_id(b"no changeset");
        let changesets = through.changesets(&[served.head, unknown]).await.unwrap();
        assert!(changesets[0].is_some() && changesets[1].is_none());
        assert_eq!(
            text(&changesets),
            text(&engine.changesets(&[served.head, unknown]).await.unwrap())
        );
        let region = through.region(&hr_id()).await.unwrap();
        assert!(region.is_some());
        assert_eq!(region, engine.region(&hr_id()).await.unwrap());
        served.stop().await;
    });
}

#[test]
fn every_write_through_the_daemon_reaches_the_server_and_answers_as_it_does() {
    run(async {
        let served = Served::start().await;
        let (through, engine) = (served.through(), &*served.engine);
        let head = served.head;

        // The nodes of a list of changes too large to be inline.
        let changes: BTreeMap<_, FileChange> = (0..2_000_u64)
            .map(|n| (path(&format!("big/f{n:05}")), write(&content(10_000 + n))))
            .collect();
        let mut nodes = Vec::new();
        FileChanges::build(&[head], &changes, |node| nodes.push(node.bytes)).unwrap();
        assert_ne!(nodes.len(), 0);
        let ids = through.put_change_lists(nodes.clone()).await.unwrap();
        assert_eq!(ids.len(), nodes.len());
        assert_eq!(ids, engine.put_change_lists(nodes).await.unwrap());

        engine.put_contents(vec![content(3)]).await.unwrap();
        let (bytes, child) = encoded(&changeset(
            &[head],
            [(path("README"), write(&content(3)))].into(),
            1_767_225_700_000,
        ));
        assert_eq!(through.put_changesets(vec![bytes]).await.unwrap(), [child]);
        assert!(engine.changesets(&[child]).await.unwrap()[0].is_some());

        // A workspace made, restored to its first version, and deleted.
        let feature = WorkspaceName::new("feature").unwrap();
        let made = through
            .make_workspace(&feature, Some(head), None)
            .await
            .unwrap();
        assert_eq!(made.head, Some(head));
        let on_server = || async { engine.workspace_info(&feature).await.unwrap() };
        assert_eq!(text(&Some(made.clone())), text(&on_server().await));
        let first = engine
            .workspace_log(&feature, None, 10)
            .await
            .unwrap()
            .entries[0]
            .version;
        let restored = through
            .restore_workspace(&feature, first, made.version)
            .await
            .unwrap();
        assert!(restored.version > made.version);
        assert_eq!(text(&Some(restored.clone())), text(&on_server().await));
        through
            .delete_workspace(&feature, restored.version)
            .await
            .unwrap();
        assert_eq!(on_server().await, None);

        let v1 = RefName::new("v1").unwrap();
        let tag = Tag {
            changeset: head,
            annotation: None,
        };
        through.make_tag(&v1, tag.clone()).await.unwrap();
        assert_eq!(engine.tag(&v1).await.unwrap(), Some(tag));

        let git = SourceName::new("git").unwrap();
        let config = Hash::from_bytes([7; 32]);
        through.declare_source(&git, config).await.unwrap();
        assert_eq!(engine.declaration(&git).await.unwrap(), Some(config));
        let commit = SourceId::new(vec![0xab; 20]).unwrap();
        through
            .map_ids(&git, vec![(commit.clone(), head)])
            .await
            .unwrap();
        assert_eq!(
            engine.mapped_ids(&git, &[commit]).await.unwrap(),
            [Some(head)]
        );

        through.remove_region(&hr_id()).await.unwrap();
        assert_eq!(engine.region(&hr_id()).await.unwrap(), None);
        served.stop().await;
    });
}

#[test]
fn what_the_daemon_kept_it_serves_while_the_server_is_away() {
    run(async {
        let served = Served::start().await;
        let through = served.through();
        let (public, secret) = (ContentId::of(&content(1)), ContentId::of(&content(2)));
        let head = served.head;

        // Read once from the server: the daemon keeps the contents in their namespaces,
        // the changeset, and its root tree, and trusts the caller in both namespaces.
        let read = || async {
            (
                through
                    .read_content_in(Namespace::PUBLIC, public)
                    .await
                    .unwrap(),
                through.read_content_in(&hr(), secret).await.unwrap(),
                text(&through.changesets(&[head]).await.unwrap()),
                through.root_tree(head).await.unwrap(),
            )
        };
        let before = read().await;
        assert_eq!(
            (&before.0, &before.1),
            (&Some(content(1)), &Some(content(2)))
        );
        assert_eq!(
            before.2,
            text(&served.engine.changesets(&[head]).await.unwrap())
        );
        let Served { server, daemon, .. } = served;
        server.stop().await;
        assert_eq!(read().await, before);
        daemon.stop().await;
    });
}

#[test]
fn the_history_of_an_attachment_and_its_old_versions_through_the_daemon_are_the_server_s() {
    run(async {
        let served = Served::start().await;
        let (through, engine) = (served.through(), &*served.engine);
        let ada = engine.clone().acting_for("ada");
        let subject = AttachSubject::Change(ChangeId::from_bytes([5; 16]));
        let (kind, name) = (
            AttachmentKind::plan(),
            AttachmentName::new("plan.md").unwrap(),
        );
        let mut versions = Vec::new();
        for n in 0..3_u64 {
            let bytes = content(500 + n);
            let put = ada.put_contents(vec![bytes]).await.unwrap()[0];
            let at = versions
                .last()
                .map(|set: &urd_engine::Attachment| set.version);
            let set = ada
                .set_attachment(&subject, &kind, &name, put, at)
                .await
                .unwrap();
            versions.push(set);
        }
        ada.remove_attachment(&subject, &kind, &name, None)
            .await
            .unwrap();
        for limit in [1, 2, 10] {
            let mut before = None;
            loop {
                let here = through
                    .attachment_history(&subject, &kind, &name, before, limit)
                    .await
                    .unwrap();
                assert_eq!(
                    here,
                    engine
                        .attachment_history(&subject, &kind, &name, before, limit)
                        .await
                        .unwrap()
                );
                match (here.more, here.versions.last()) {
                    (true, Some(last)) => before = Some(last.version),
                    _ => break,
                }
            }
        }
        for set in &versions {
            let read = through
                .attachment_version(&subject, &kind, &name, set.version)
                .await
                .unwrap();
            assert_eq!(&read, set);
        }
        let never = versions[2].version + 1_000;
        assert_eq!(
            text(
                &through
                    .attachment_version(&subject, &kind, &name, never)
                    .await
            ),
            text(&Err::<(), _>(Error::Refused(Refusal::Attachment(
                AttachmentRefusal::NoSuchVersion { version: never }
            ))))
        );
        served.stop().await;
    });
}
