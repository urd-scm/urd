//! A sync through a server: what the server answers is what the engine made, the stack
//! rebased and what does not settle kept as a conflict with its context; and a sync the
//! repository refuses comes back to the caller as the same refusal.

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
    Error, RefName, RefRules, Refusal, RepoApi, SyncOnto, SyncRequest, WorkspaceName,
};
use urd_env::RealEnv;
use urd_rpc::RemoteClient;
use urd_types::changeset::Changeset;
use urd_types::id::{ChangeId, ChangesetId};
use urd_types::tree::Entry;

fn ws(text: &str) -> WorkspaceName {
    WorkspaceName::new(text).unwrap()
}

/// A changeset child of `parent` that writes `file` as `bytes`, with the change id and the
/// time `n`; its contents put first through `client`.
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
    let mut made = common::changeset(&parents, changes, i64::from(n));
    made.change_id = Some(ChangeId::from_bytes([n; 16]));
    made.message = format!("change {n}");
    made
}

#[test]
fn a_sync_through_a_server_answers_what_the_engine_made() {
    run(async {
        let env = RealEnv::new();
        let repo = Repo::new(Frozen(env.clone())).await;
        let server = Server::start(&env, vec![("mono", Arc::clone(&repo.engine))]).await;
        let client = server.client(&env, "mono");
        let (root_bytes, _) = encoded(&known(&client, None, "f", b"1\n2\n3\n", 1).await);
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
        let (one_bytes, one) = encoded(&known(&client, Some(root), "f", b"1\nours\n3\n", 2).await);
        let (two_bytes, two) = encoded(&known(&client, Some(one), "g", b"g\n", 3).await);
        let created = client
            .create_changesets(&ws("w"), vec![one_bytes, two_bytes], info.version)
            .await
            .unwrap();
        // The other side: a changeset of `main` that changes the same line.
        let (theirs_bytes, theirs) =
            encoded(&known(&client, Some(root), "f", b"1\ntheirs\n3\n", 4).await);
        client.put_changesets(vec![theirs_bytes]).await.unwrap();
        client.move_ref(&main, theirs, made.version).await.unwrap();

        let synced = client
            .sync(SyncRequest {
                workspace: ws("w"),
                expected: created.version,
                onto: SyncOnto::Ref(main.clone()),
                committer: None,
            })
            .await
            .unwrap();
        assert_eq!(synced.before, Some(two));
        assert_eq!((synced.base, synced.onto), (Some(root), theirs));
        let olds: Vec<_> = synced.rebased.iter().map(|&(old, _)| old).collect();
        assert_eq!(olds, [one, two]);
        assert_eq!(
            client.workspace(&ws("w")).await.unwrap(),
            Some(synced.workspace)
        );
        // The conflict, its context read through the server as the engine gave it.
        assert_eq!(synced.conflicts.len(), 1);
        let kept = &synced.conflicts[0];
        assert_eq!(kept.changeset, synced.rebased[0].1);
        assert_eq!(kept.about.path, path("f"));
        let context = kept.about.context.as_deref().unwrap();
        assert_eq!(context.hunks.len(), 1);
        assert_eq!(context.hunks[0].ours_text, b"ours\n");
        assert_eq!(context.hunks[0].theirs_text, b"theirs\n");
        assert_eq!(context.why.len(), 1);
        assert_eq!(context.why[0].id, theirs);
        assert_eq!(context.why[0].message, "change 4");
        let head = synced.workspace.head.unwrap();
        assert_eq!(
            client.entry(head, &path("f")).await.unwrap(),
            Some(Entry::Conflict {
                conflict: kept.conflict
            })
        );

        // A version not the workspace's: refused, the workspace as it is.
        let stale = client
            .sync(SyncRequest {
                workspace: ws("w"),
                expected: created.version,
                onto: SyncOnto::Changeset(theirs),
                committer: None,
            })
            .await
            .unwrap_err();
        assert!(matches!(stale, Error::Moved { now: Some(_) }), "{stale:?}");
        // Onto the conflicted head: the same refusal as the engine's.
        let refused = client
            .sync(SyncRequest {
                workspace: ws("w"),
                expected: synced.workspace.version,
                onto: SyncOnto::Changeset(head),
                committer: None,
            })
            .await
            .unwrap_err();
        let Error::Refused(Refusal::Conflicted { changeset, paths }) = refused else {
            panic!("{refused:?}");
        };
        assert_eq!((changeset, paths), (head, vec![path("f")]));
        server.stop().await;
    });
}
