//! An amend through a server: what the server answers is what the engine made, the changesets
//! above rebased; the versions of a change read through it are the engine's; and an amend
//! the repository refuses comes back to the caller as the same refusal.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::collections::BTreeMap;
use std::sync::Arc;

use common::{Frozen, Repo, Server, content, encoded, path, run, write};
use urd_engine::{
    Amend, AmendRefusal, Contents, Edit, Error, RefName, RefRules, Refusal, RepoApi, VersionCause,
    WorkspaceName,
};
use urd_env::RealEnv;
use urd_rpc::RemoteClient;
use urd_types::changeset::{Changeset, FileKind};
use urd_types::id::{ChangeId, ChangesetId, ContentId};

fn ws(text: &str) -> WorkspaceName {
    WorkspaceName::new(text).unwrap()
}

/// A changeset child of `parent` that writes `file` with the content numbered `n`, with a
/// change id of its own; its contents put first through `client`.
async fn known(
    client: &RemoteClient,
    parent: Option<ChangesetId>,
    file: &str,
    n: u64,
) -> Changeset {
    client.put_contents(vec![content(n)]).await.unwrap();
    let changes = BTreeMap::from([(path(file), write(&content(n)))]);
    let parents: Vec<ChangesetId> = parent.into_iter().collect();
    let mut made = common::changeset(&parents, changes, i64::try_from(n).unwrap());
    made.change_id = Some(ChangeId::from_bytes([u8::try_from(n).unwrap(); 16]));
    made
}

#[test]
fn an_amend_through_a_server_answers_what_the_engine_made() {
    run(async {
        let env = RealEnv::new();
        let repo = Repo::new(Frozen(env.clone())).await;
        let server = Server::start(&env, vec![("mono", Arc::clone(&repo.engine))]).await;
        let client = server.client(&env, "mono");
        let (root_bytes, _) = encoded(&known(&client, None, "r", 1).await);
        let root = client.put_changesets(vec![root_bytes]).await.unwrap()[0];
        let main = RefName::new("main").unwrap();
        client
            .make_ref(&main, root, RefRules::default())
            .await
            .unwrap();
        let info = client
            .make_workspace(&ws("w"), Some(root), None)
            .await
            .unwrap();
        let (one_bytes, one) = encoded(&known(&client, Some(root), "a", 2).await);
        let (two_bytes, two) = encoded(&known(&client, Some(one), "b", 3).await);
        let created = client
            .create_changesets(&ws("w"), vec![one_bytes, two_bytes], info.version)
            .await
            .unwrap();
        assert_eq!(created.head, two);

        // Lower in the stack: the head rebased, the answer the engine's.
        client.put_contents(vec![content(4)]).await.unwrap();
        let edit = Edit::Put {
            contents: Contents::Id(ContentId::of(&content(4))),
            kind: FileKind::Regular,
        };
        let amended = client
            .amend(Amend {
                workspace: ws("w"),
                expected: created.version,
                onto: Some(main.clone()),
                target: one,
                edits: BTreeMap::from([(path("a"), edit)]),
                message: Some("one, again".to_owned()),
                committer: None,
                agent: None,
            })
            .await
            .unwrap();
        assert_eq!(amended.old, one);
        assert_ne!(amended.new, one);
        assert_eq!(amended.rebased.len(), 1);
        assert_eq!(amended.rebased[0].0, two);
        assert_eq!(amended.merged, Vec::new());
        assert_eq!(
            client.workspace(&ws("w")).await.unwrap(),
            Some(amended.workspace)
        );
        assert_eq!(amended.workspace.head, Some(amended.rebased[0].1));
        let made = client.changesets(&[amended.new]).await.unwrap();
        let made = made[0].as_ref().unwrap();
        assert_eq!(made.message, "one, again");
        assert_eq!(made.change_id, Some(ChangeId::from_bytes([2; 16])));

        // The versions, through the server as in the engine.
        let change = ChangeId::from_bytes([3; 16]);
        let through = client.change_versions(change, None, 10).await.unwrap();
        let direct = repo.engine.change_versions(change, None, 10).await.unwrap();
        assert_eq!(through, direct);
        let causes: Vec<VersionCause> = through.versions.iter().map(|v| v.cause).collect();
        assert_eq!(causes, [VersionCause::Commit, VersionCause::Rebase]);
        assert_eq!(through.versions[1].from, Some(two));
        let after = client
            .change_versions(change, Some(through.versions[0].revision), 10)
            .await
            .unwrap();
        assert_eq!(after.versions, through.versions[1..]);

        // A changeset of the ref: refused, the same refusal; and a version not the
        // workspace's.
        let refused = client
            .amend(Amend {
                workspace: ws("w"),
                expected: amended.workspace.version,
                onto: Some(main.clone()),
                target: root,
                edits: BTreeMap::new(),
                message: Some("no".to_owned()),
                committer: None,
                agent: None,
            })
            .await
            .unwrap_err();
        let Error::Refused(Refusal::Amend(why)) = refused else {
            panic!("{refused:?}");
        };
        assert_eq!(*why, AmendRefusal::NotInStack { changeset: root });
        let stale = client
            .amend(Amend {
                workspace: ws("w"),
                expected: created.version,
                onto: Some(main),
                target: amended.new,
                edits: BTreeMap::new(),
                message: Some("late".to_owned()),
                committer: None,
                agent: None,
            })
            .await
            .unwrap_err();
        assert!(matches!(stale, Error::Moved { now: Some(_) }), "{stale:?}");
        server.stop().await;
    });
}
