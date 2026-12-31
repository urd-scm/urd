//! Bubbles through the server: a client that names its workspace writes the workspace's
//! bubble, which a client that names none does not see; a land promotes what it lands, so
//! that every client reads it; a workspace deleted comes back whole, and one set to expire
//! says when, after a restart too.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use common::{Running, changeset, commit, encoded, folder_with, run};
use urd_engine::{LandRequest, RefName, RefRules, RepoApi, WorkspaceName};
use urd_types::id::ContentId;
use urdd::Config;

#[test]
fn a_client_in_a_workspace_writes_its_bubble_and_a_land_promotes_what_it_lands() {
    run(async {
        let (_scratch, dir) = folder_with(&Config::default(), &["mono"]).await;
        let server = Running::start(&dir).await;
        let repo = server.client("mono");
        let main = RefName::new("main").unwrap();
        let (first, _) = commit(&repo, None, 1, "a.txt", b"one\n", 1).await;
        repo.make_ref(&main, first, RefRules::default())
            .await
            .unwrap();
        let name = WorkspaceName::new("topic").unwrap();
        let made = repo
            .make_workspace(&name, Some(first), Some(&main))
            .await
            .unwrap();
        assert!(made.bubble.is_some(), "{made:?}");

        // In the workspace: its contents and its changeset, which no other client sees.
        let inside = repo.clone().in_workspace(&name);
        let bytes = b"unlanded\n";
        inside.put_contents(vec![bytes.to_vec()]).await.unwrap();
        let (encoded, id) = encoded(&changeset(&[first], "b.txt", bytes, 2));
        let created = inside
            .create_changesets(&name, vec![encoded], made.version)
            .await
            .unwrap();
        assert_eq!(created.head, id);
        assert_eq!(repo.changesets(&[id]).await.unwrap(), [None]);
        assert_eq!(repo.read_content(ContentId::of(bytes)).await.unwrap(), None);
        assert!(inside.changesets(&[id]).await.unwrap()[0].is_some());

        // Landed, it is every client's.
        let landed = inside
            .land(LandRequest {
                workspace: name.clone(),
                expected: created.version,
                onto: main.clone(),
                squash: false,
                message: None,
                agent: None,
            })
            .await
            .unwrap();
        assert_eq!(landed.after.head, id);
        assert!(repo.changesets(&[id]).await.unwrap()[0].is_some());
        assert_eq!(
            repo.read_content(ContentId::of(bytes))
                .await
                .unwrap()
                .as_deref(),
            Some(&bytes[..])
        );

        // Set to expire, then deleted, then brought back whole.
        let info = repo.workspace_info(&name).await.unwrap().unwrap();
        let expires = 4_102_444_800_000;
        let set = repo
            .set_workspace_expiry(&name, Some(expires), info.version)
            .await
            .unwrap();
        assert_eq!(set.expires, Some(expires));
        repo.delete_workspace(&name, set.version).await.unwrap();
        assert_eq!(repo.workspace_info(&name).await.unwrap(), None);
        server.stop().await;

        let server = Running::start(&dir).await;
        let repo = server.client("mono");
        let back = repo.undelete_workspace(&name).await.unwrap();
        assert_eq!(back.head, Some(id));
        assert_eq!(back.bubble, made.bubble);
        assert_eq!(back.expires, Some(expires));
        let page = repo.workspaces(None, None, 10).await.unwrap();
        let listed = page.workspaces.iter().find(|(n, _)| *n == name).unwrap();
        assert!(listed.1.bytes.is_some(), "{page:?}");
        server.stop().await;
    });
}
