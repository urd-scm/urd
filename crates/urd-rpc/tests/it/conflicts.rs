//! A conflicted workspace through a server: its conflicts listed with why the other side
//! changed them, each conflict object read with the rights of its path's namespace, a
//! comparison that marks the conflicted paths, the objects of its tree fetched with their
//! conflicts, and a tag that refuses it.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::collections::BTreeMap;
use std::sync::Arc;

use common::{Frozen, Repo, Server, encoded, path, run, write};
use urd_engine::{
    Error, RefName, RefRules, Refusal, RepoApi, SyncOnto, SyncRequest, Synced, Tag, WorkspaceName,
};
use urd_env::RealEnv;
use urd_rpc::RemoteClient;
use urd_store::{MemObjects, Namespace, ObjectBackend as _};
use urd_types::changeset::Changeset;
use urd_types::id::ChangesetId;
use urd_types::object::Object as _;
use urd_types::shard::Change;
use urd_types::tree::Leaf;

fn ws(text: &str) -> WorkspaceName {
    WorkspaceName::new(text).unwrap()
}

/// A changeset child of `parent` that writes `file` as `bytes`, at the time `n`; its
/// contents put first through `client`.
async fn known(
    client: &RemoteClient,
    parent: Option<ChangesetId>,
    file: &str,
    bytes: &[u8],
    n: u8,
) -> Changeset {
    client.put_contents(vec![bytes.to_vec()]).await.unwrap();
    let changes = BTreeMap::from([(path(file), write(bytes))]);
    let parents: Vec<ChangesetId> = parent.into_iter().collect();
    common::changeset(&parents, changes, i64::from(n))
}

/// Through `client`: `main` at a root that writes `f`, the workspace `w` changing it on the
/// root, `main` moved to a changeset that changes it otherwise, then the workspace synced
/// onto `main`, which holds the conflict: the root, the changeset of `main`, and the sync's
/// answer.
async fn held(client: &RemoteClient) -> (ChangesetId, ChangesetId, Synced) {
    let (root_bytes, _) = encoded(&known(client, None, "f", b"1\n2\n3\n", 1).await);
    let root = client.put_changesets(vec![root_bytes]).await.unwrap()[0];
    let main = RefName::new("main").unwrap();
    let made = client
        .make_ref(&main, root, RefRules::default())
        .await
        .unwrap();
    let info = client
        .make_workspace(&ws("w"), Some(root), None)
        .await
        .unwrap();
    let (ours_bytes, _) = encoded(&known(client, Some(root), "f", b"1\nours\n3\n", 2).await);
    let created = client
        .create_changesets(&ws("w"), vec![ours_bytes], info.version)
        .await
        .unwrap();
    let (theirs_bytes, theirs) =
        encoded(&known(client, Some(root), "f", b"1\ntheirs\n3\n", 3).await);
    client.put_changesets(vec![theirs_bytes]).await.unwrap();
    client.move_ref(&main, theirs, made.version).await.unwrap();
    let synced = client
        .sync(SyncRequest {
            workspace: ws("w"),
            expected: created.version,
            onto: SyncOnto::Ref(main),
            committer: None,
        })
        .await
        .unwrap();
    (root, theirs, synced)
}

#[test]
fn a_conflicted_workspace_reads_through_a_server() {
    run(async {
        let env = RealEnv::new();
        let repo = Repo::new(Frozen(env.clone())).await;
        let server = Server::with_objects(
            &env,
            vec![("mono", Arc::clone(&repo.engine), repo.objects.clone())],
        )
        .await;
        let client = server.client(&env, "mono");
        let (root, theirs, synced) = held(&client).await;
        let head = synced.workspace.head.unwrap();
        let id = synced.conflicts[0].conflict;

        // Listed, with why the other side changed it as the sync answered it, and read whole.
        let listed = client.conflicts(head).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!((&listed[0].path, listed[0].conflict), (&path("f"), id));
        let why: Vec<ChangesetId> = listed[0].why.iter().map(|other| other.id).collect();
        assert_eq!(why, [theirs]);
        let answered = synced.conflicts[0].about.context.as_deref().unwrap();
        assert_eq!(listed[0].why, answered.why);
        assert_eq!(client.conflicts(root).await.unwrap(), []);
        let conflict = client
            .read_conflict_in(&Namespace::Public, id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(conflict.id(), id);
        assert_eq!(
            conflict.ours().map(|file| file.content),
            Some(urd_types::id::ContentId::of(b"1\nours\n3\n"))
        );
        let absent = urd_types::id::ConflictId::from_hash(urd_types::Hash::from_bytes([3; 32]));
        assert_eq!(
            client
                .read_conflict_in(&Namespace::Public, absent)
                .await
                .unwrap(),
            None
        );

        // A comparison marks the path.
        let page = client
            .changed_files(Some(theirs), Some(head), None, 10)
            .await
            .unwrap();
        assert_eq!(page.files.len(), 1);
        let Change::Changed { before, after } = page.conflicted[0].1 else {
            panic!("{:?}", page.conflicted);
        };
        assert!(matches!(before, Leaf::File(_)));
        assert_eq!(after, Leaf::Conflict(id));

        // Fetched with the tree, where its path's contents go.
        let store = MemObjects::new();
        let tree = client.root_tree(head).await.unwrap();
        client
            .objects()
            .fetch(tree, &store, urd_rpc::Trees::Expand)
            .await
            .unwrap();
        assert!(store.has(id.hash()).await.unwrap());
        let levels = MemObjects::new();
        client
            .objects()
            .fetch(tree, &levels, urd_rpc::Trees::Levels)
            .await
            .unwrap();
        assert!(levels.has(id.hash()).await.unwrap());

        // No tag takes it.
        let refused = client
            .make_tag(
                &RefName::new("v1").unwrap(),
                Tag {
                    changeset: head,
                    annotation: None,
                },
            )
            .await
            .unwrap_err();
        let Error::Refused(Refusal::Conflicted { changeset, paths }) = refused else {
            panic!("{refused:?}");
        };
        assert_eq!((changeset, paths), (head, vec![path("f")]));
        server.stop().await;
    });
}
