//! The ref a workspace works toward, over the wire: given at its making and answered with
//! it, in its lists and by its log's moves; set again by its owner, or a token that
//! administers the repository, and refused to another writer, as every write of a workspace
//! is, and to a reader.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::sync::Arc;
use std::time::Duration;

use common::{MemEngine, Server, run};
use urd_auth::{Grant, Op, Repos, RootKey, Token, Verifier};
use urd_engine::state::Cause;
use urd_engine::{
    Engine, Error, RefName, Refusal, RepoApi, Transport, TransportKind, WorkspaceInfo,
    WorkspaceName,
};
use urd_env::{Env, RealEnv};
use urd_meta::MemMeta;
use urd_rpc::{Guard, RemoteClient, Resolve, ServiceOptions};
use urd_store::MemObjects;

/// The repository `mono`, served to each caller as an engine that acts for them.
struct Acting {
    engine: Arc<MemEngine<RealEnv>>,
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
}

/// A server of `mono` that checks the tokens of its key.
struct Checked {
    env: RealEnv,
    key: RootKey,
    server: Server,
}

impl Checked {
    async fn start() -> Self {
        let env = RealEnv::new();
        let key = RootKey::generate(&env).unwrap();
        let verifier = Arc::new(Verifier::new(key.public()));
        let (engine, _) = Engine::init(env.clone(), MemObjects::new(), MemMeta::new())
            .await
            .unwrap();
        let options = ServiceOptions::default().with_interceptor(Arc::new(Guard::repositories(
            env.clone(),
            Arc::clone(&verifier),
        )));
        let acting = Acting {
            engine: Arc::new(engine),
        };
        let server = Server::with_router(&env, urd_rpc::router_with(acting, &options)).await;
        Self { env, key, server }
    }

    /// A client of `mono` with a token of `user` that allows `op`.
    fn client(&self, user: &str, op: Op) -> RemoteClient {
        let grant = Grant {
            user: user.to_owned(),
            repos: Repos::One("mono".to_owned()),
            op,
            expires: self.env.now() + Duration::from_hours(1),
        };
        let token: Token = self.key.mint(&self.env, &grant).unwrap();
        self.server.client(&self.env, "mono").with_token(&token)
    }
}

fn ws(name: &str) -> WorkspaceName {
    WorkspaceName::new(name).unwrap()
}

fn reference(name: &str) -> RefName {
    RefName::new(name).unwrap()
}

#[test]
fn the_ref_of_a_workspace_crosses_the_wire_and_only_its_owner_or_an_admin_sets_it() {
    run(async {
        let checked = Checked::start().await;
        let ada = checked.client("ada", Op::Write);
        let release = reference("release");
        let made = ada
            .make_workspace(&ws("w"), None, Some(&release))
            .await
            .unwrap();
        assert_eq!(made.onto, Some(release.clone()));
        assert_eq!(made.owner.as_deref(), Some("ada"));
        assert_eq!(
            ada.workspace_info(&ws("w")).await.unwrap(),
            Some(made.clone())
        );
        // A listing says the size of its bubble too, empty.
        let page = ada.workspaces(Some("ada"), None, 10).await.unwrap();
        let listed = WorkspaceInfo {
            bytes: Some(0),
            ..made.clone()
        };
        assert_eq!(page.workspaces, [(ws("w"), listed)]);

        // Its owner sets it: the answer and the log say so.
        let main = reference("main");
        let set = ada
            .set_workspace_onto(&ws("w"), Some(&main), made.version)
            .await
            .unwrap();
        assert_eq!(set.onto, Some(main.clone()));
        let log = ada.workspace_log(&ws("w"), None, 10).await.unwrap();
        assert_eq!(log.entries[0].version, set.version);
        assert_eq!(log.entries[0].moved.cause, Cause::Retargeted);
        assert_eq!(log.entries[0].moved.by.as_deref(), Some("ada"));

        // Another writer is refused, naming the owner; a reader is denied.
        let bob = checked.client("bob", Op::Write);
        match bob
            .set_workspace_onto(&ws("w"), Some(&release), set.version)
            .await
        {
            Err(Error::Refused(Refusal::NotOwner { name, owner })) => {
                assert_eq!((name, owner.as_deref()), (ws("w"), Some("ada")));
            }
            other => panic!("not refused to another: {other:?}"),
        }
        let reader = checked.client("ada", Op::Read);
        match reader
            .set_workspace_onto(&ws("w"), Some(&release), set.version)
            .await
        {
            Err(Error::Transport(Transport {
                kind: TransportKind::Denied,
                ..
            })) => {}
            other => panic!("not denied to a reader: {other:?}"),
        }
        assert_eq!(
            ada.workspace_info(&ws("w")).await.unwrap().unwrap().onto,
            Some(main)
        );

        // A token that administers the repository sets it; a token of no workspace's owner
        // sets that of `default`, which has none.
        let root = checked.client("root", Op::Admin);
        let cleared = root
            .set_workspace_onto(&ws("w"), None, set.version)
            .await
            .unwrap();
        assert_eq!(cleared.onto, None);
        let default = WorkspaceName::default_workspace();
        let at = bob.workspace_info(&default).await.unwrap().unwrap();
        let set = bob
            .set_workspace_onto(&default, Some(&release), at.version)
            .await
            .unwrap();
        assert_eq!(set.onto, Some(release));
        checked.server.stop().await;
    });
}
