//! The rules of lands of a ref over the wire: on a server that checks tokens and whose
//! repository acts for each caller, `SetRefRules` is for a token that administers the
//! repository, and a writer's is denied; the rules, the refs that carry them and the lands
//! they refuse come back as the engine gives them; and a tree is attested by its id.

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

use common::{MemEngine, Server, changeset, content, encoded, path, run, write};
use urd_auth::{Grant, Op, Repos, RootKey, Token, Verifier};
use urd_engine::state::{RefLogEntry, ref_log_prefix};
use urd_engine::{
    About, Approvals, AttestationKind, Engine, Error, LandRefusal, LandRequest, Moves, NotCounted,
    RefName, RefRules, RefRulesRefusal, Refusal, RepoApi, Subject, Tested, TransportKind,
    Unapproved, Uncounted, WorkspaceName,
};
use urd_env::{Env, RealEnv};
use urd_meta::{KeyRange, MemMeta, MetaBackend};
use urd_rpc::{Guard, RemoteClient, Resolve, ServiceOptions};
use urd_store::MemObjects;
use urd_types::agent::{Agent, AgentId, Model};
use urd_types::id::{ChangesetId, TreeId};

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
            Some(caller) => {
                let writes = extensions
                    .get::<urd_rpc::Writes>()
                    .is_some_and(|writes| writes.0);
                Arc::new(
                    (*engine)
                        .clone()
                        .checked_for(caller.user.clone())
                        .writing(writes),
                )
            }
            None => engine,
        })
    }
}

/// A server of `mono` that checks the tokens of its key, with `main` at a first changeset.
struct Checked {
    env: RealEnv,
    key: RootKey,
    meta: MemMeta,
    engine: Arc<MemEngine<RealEnv>>,
    head: ChangesetId,
    server: Server,
}

impl Checked {
    async fn start() -> Self {
        let env = RealEnv::new();
        let key = RootKey::generate(&env).unwrap();
        let verifier = Arc::new(Verifier::new(key.public()));
        let meta = MemMeta::new();
        let (engine, _) = Engine::init(env.clone(), MemObjects::new(), meta.clone())
            .await
            .unwrap();
        engine
            .put_contents((1..20).map(content).collect())
            .await
            .unwrap();
        let changes = BTreeMap::from([
            (path("README"), write(&content(1))),
            (path("src/lib.rs"), write(&content(2))),
        ]);
        let (bytes, head) = encoded(&changeset(&[], changes, 1_767_225_600_000));
        engine
            .create_changesets(&WorkspaceName::default_workspace(), vec![bytes], 1)
            .await
            .unwrap();
        engine
            .make_ref(&main(), head, RefRules::default())
            .await
            .unwrap();
        let engine = Arc::new(engine);
        let options = ServiceOptions::default().with_interceptor(Arc::new(Guard::repositories(
            env.clone(),
            Arc::clone(&verifier),
        )));
        let acting = Acting {
            engine: Arc::clone(&engine),
        };
        let server = Server::with_router(&env, urd_rpc::router_with(acting, &options)).await;
        Self {
            env,
            key,
            meta,
            engine,
            head,
            server,
        }
    }

    fn token(&self, user: &str, op: Op) -> Token {
        self.key
            .mint(
                &self.env,
                &Grant {
                    user: user.to_owned(),
                    repos: Repos::One("mono".to_owned()),
                    op,
                    expires: self.env.now() + Duration::from_hours(1),
                },
            )
            .unwrap()
    }

    /// A client of `mono` with a token of `user` that allows `op`.
    fn client(&self, user: &str, op: Op) -> RemoteClient {
        let token = self.token(user, op);
        self.server.client(&self.env, "mono").with_token(&token)
    }
}

fn main() -> RefName {
    RefName::new("main").unwrap()
}

fn kind(text: &str) -> AttestationKind {
    AttestationKind::new(text).unwrap()
}

fn ws(text: &str) -> WorkspaceName {
    WorkspaceName::new(text).unwrap()
}

fn refused<T: std::fmt::Debug>(result: Result<T, Error>) -> Refusal {
    match result {
        Err(Error::Refused(refusal)) => refusal,
        other => panic!("not a refusal: {other:?}"),
    }
}

fn transport<T: std::fmt::Debug>(result: Result<T, Error>) -> TransportKind {
    match result {
        Err(Error::Transport(transport)) => transport.kind,
        other => panic!("not a failure of the transport: {other:?}"),
    }
}

/// Every rule, as a ref keeps them.
fn all_rules() -> RefRules {
    RefRules {
        moves: Moves::Forward,
        tested: Some(Box::new(Tested {
            kind: kind("ci/linux"),
            by: vec!["ci-bot".to_owned(), "ci-mac".to_owned()],
        })),
        approvals: Some(Box::new(Approvals {
            count: 2,
            kind: kind("review"),
            paths: vec![path("api/v1"), path("src")],
            approvers: vec!["bob".to_owned(), "cleo".to_owned()],
            refuse_self: false,
            by: Vec::new(),
            counting: urd_engine::Counting::PerIdentity,
        })),
        strict: true,
        squash: true,
    }
}

/// Makes the workspace `name` at `base` through `client`, with a changeset that writes
/// `file`: the changeset and the workspace's version.
async fn work(
    client: &RemoteClient,
    name: &str,
    base: ChangesetId,
    file: &str,
    n: u64,
) -> (ChangesetId, u64) {
    let info = client
        .make_workspace(&ws(name), Some(base), None)
        .await
        .unwrap();
    let changes = BTreeMap::from([(path(file), write(&content(n)))]);
    let (bytes, id) = encoded(&changeset(
        &[base],
        changes,
        1_767_225_600_000 + i64::try_from(n).unwrap(),
    ));
    let created = client
        .create_changesets(&ws(name), vec![bytes], info.version)
        .await
        .unwrap();
    (id, created.version)
}

fn land(name: &str, expected: u64, squash: bool) -> LandRequest {
    LandRequest {
        workspace: ws(name),
        expected,
        onto: main(),
        squash,
        message: None,
        agent: None,
    }
}

#[test]
fn rules_are_set_by_an_admin_alone_and_come_back_as_the_repository_keeps_them() {
    run(async {
        let checked = Checked::start().await;
        let writer = checked.client("ada", Op::Write);
        let admin = checked.client("root", Op::Admin);
        let before = writer.reference(&main()).await.unwrap().unwrap();
        // A writer's: denied, nothing changed.
        assert_eq!(
            transport(
                writer
                    .set_ref_rules(&main(), all_rules(), before.version)
                    .await
            ),
            TransportKind::Denied
        );
        assert_eq!(
            writer.reference(&main()).await.unwrap(),
            Some(before.clone())
        );
        // An admin's: set, the answer the ref as it is, logged as the admin's.
        let set = admin
            .set_ref_rules(&main(), all_rules(), before.version)
            .await
            .unwrap();
        assert_eq!(set.rules, all_rules());
        assert_eq!(
            checked.engine.reference(&main()).await.unwrap(),
            Some(set.clone())
        );
        assert_eq!(writer.reference(&main()).await.unwrap(), Some(set.clone()));
        assert_eq!(
            writer.refs(None, 10).await.unwrap().refs,
            [(main(), set.clone())]
        );
        let log = checked
            .meta
            .scan(KeyRange::prefix(&ref_log_prefix(&main())), usize::MAX)
            .await
            .unwrap()
            .value;
        let (key, entry) = log.last().unwrap();
        let RefLogEntry::Rules(change) = RefLogEntry::decode(key, &entry.value).unwrap() else {
            panic!("not a change of the rules");
        };
        assert_eq!(change.by.as_deref(), Some("root"));
        assert_eq!(
            (change.before, change.after),
            (RefRules::default(), all_rules())
        );
        // A version gone: the ref as it is.
        match admin
            .set_ref_rules(&main(), RefRules::default(), before.version)
            .await
        {
            Err(Error::RefMoved { now }) => assert_eq!(now, Some(set.clone())),
            other => panic!("not a lost race: {other:?}"),
        }
        // A bound broken: the engine's refusal.
        let none = RefRules {
            approvals: Some(Box::new(Approvals {
                count: 0,
                kind: kind("approval"),
                paths: Vec::new(),
                approvers: Vec::new(),
                refuse_self: false,
                by: Vec::new(),
                counting: urd_engine::Counting::PerIdentity,
            })),
            ..RefRules::default()
        };
        assert_eq!(
            refused(admin.set_ref_rules(&main(), none, set.version).await),
            Refusal::RefRules(RefRulesRefusal::Approvals { count: 0, max: 64 })
        );
        // A tested tree that no one may attest.
        let untestable = RefRules {
            tested: Some(Box::new(Tested {
                kind: kind("ci"),
                by: Vec::new(),
            })),
            ..RefRules::default()
        };
        assert_eq!(
            refused(admin.set_ref_rules(&main(), untestable, set.version).await),
            Refusal::RefRules(RefRulesRefusal::NoTesters)
        );
        // A writer's move of the ref: refused, the ref moves only by a land.
        let (bytes, next) = encoded(&changeset(
            &[checked.head],
            BTreeMap::from([(path("a"), write(&content(3)))]),
            1_767_225_600_001,
        ));
        writer.put_changesets(vec![bytes]).await.unwrap();
        assert_eq!(
            refused(writer.move_ref(&main(), next, set.version).await),
            Refusal::RefRules(RefRulesRefusal::LandsOnly { name: main() })
        );
        // A ref made with them over the wire keeps them all.
        let other = RefName::new("release").unwrap();
        let made = admin
            .make_ref(&other, checked.head, all_rules())
            .await
            .unwrap();
        assert_eq!(made.rules, all_rules());
        assert_eq!(checked.engine.reference(&other).await.unwrap(), Some(made));
        checked.server.stop().await;
    });
}

/// Approves `id` through `rita`, a reader: the land of `w` at `version` through `ada` is
/// still refused, and the refusal says why her approval did not count.
async fn uncounted_reader(ada: &RemoteClient, rita: &RemoteClient, id: ChangesetId, version: u64) {
    rita.attest(id, About::Change, &kind("approval"), None, None, None)
        .await
        .unwrap();
    let Refusal::Land(why) = refused(ada.land(land("w", version, true)).await) else {
        panic!("not a refusal of a land");
    };
    let LandRefusal::Unapproved { changesets, .. } = *why else {
        panic!("not unapproved: {why:?}");
    };
    assert_eq!(changesets[0].approvals, 0);
    assert_eq!(
        changesets[0].uncounted,
        [Uncounted {
            by: "rita".to_owned(),
            agent: None,
            why: NotCounted::NotWriter,
        }]
    );
}

/// Lands the workspace `w` at `version` through `ada`, by an agent of hers, onto `main`,
/// whose tree is then `tree`: the ref's log names the agent beside her.
async fn lands_by_an_agent(checked: &Checked, ada: &RemoteClient, version: u64, tree: TreeId) {
    let agent = Agent {
        model: Model::new("acme,large,2.1").unwrap(),
        id: Some(AgentId::new("run-7").unwrap()),
        program: None,
    };
    let request = LandRequest {
        agent: Some(Box::new(agent.clone())),
        ..land("w", version, true)
    };
    let landed = ada.land(request).await.unwrap();
    assert_eq!(ada.root_tree(landed.after.head).await.unwrap(), tree);
    let log = checked
        .meta
        .scan(KeyRange::prefix(&ref_log_prefix(&main())), usize::MAX)
        .await
        .unwrap()
        .value;
    let (key, entry) = log.last().unwrap();
    let RefLogEntry::Land(lands) = RefLogEntry::decode(key, &entry.value).unwrap() else {
        panic!("not lands");
    };
    assert_eq!(lands.lands[0].by.as_deref(), Some("ada"));
    assert_eq!(lands.lands[0].agent, Some(agent));
}

#[test]
fn the_lands_the_rules_refuse_come_back_as_the_engine_refuses_them() {
    run(async {
        let checked = Checked::start().await;
        let admin = checked.client("root", Op::Admin);
        let ada = checked.client("ada", Op::Write);
        let rita = checked.client("rita", Op::Read);
        let bob = checked.client("bob", Op::Write);
        let ci = checked.client("ci-bot", Op::Read);
        let now = admin.reference(&main()).await.unwrap().unwrap();
        let rules = RefRules {
            tested: Some(Box::new(Tested {
                kind: kind("ci"),
                by: vec!["ci-bot".to_owned()],
            })),
            approvals: Some(Box::new(Approvals::new(1, kind("approval")))),
            squash: true,
            ..RefRules::default()
        };
        admin
            .set_ref_rules(&main(), rules, now.version)
            .await
            .unwrap();
        let (id, version) = work(&ada, "w", checked.head, "src/lib.rs", 5).await;
        // Not squashed.
        let direct = checked.engine.land(land("w", version, false)).await;
        assert_eq!(
            refused(ada.land(land("w", version, false)).await),
            refused(direct)
        );
        // Unapproved: the changeset, its patch id, how many it has and needs.
        let patch = ada.changesets(&[id]).await.unwrap()[0]
            .as_ref()
            .unwrap()
            .patch_id(|_| None)
            .unwrap();
        assert_eq!(
            refused(ada.land(land("w", version, true)).await),
            Refusal::Land(Box::new(LandRefusal::Unapproved {
                kind: kind("approval"),
                changesets: vec![Unapproved {
                    id,
                    patch,
                    approvals: 0,
                    needed: 1,
                    uncounted: Vec::new(),
                }],
            }))
        );
        // A reader's approval does not count, and the refusal says so; a writer's does.
        uncounted_reader(&ada, &rita, id, version).await;
        bob.attest(id, About::Change, &kind("approval"), None, None, None)
            .await
            .unwrap();
        // Untested: the tree it would move to, which CI reads by its id.
        let Refusal::Land(why) = refused(ada.land(land("w", version, true)).await) else {
            panic!("not a refusal of a land");
        };
        let LandRefusal::Untested { tree, kind: which } = *why else {
            panic!("not untested: {why:?}");
        };
        assert_eq!(which, kind("ci"));
        let listed = ci.list_tree(tree, None, 10).await.unwrap();
        let names: Vec<&str> = listed
            .entries
            .iter()
            .map(|(name, _)| name.as_str())
            .collect();
        assert_eq!(names, ["README", "src"]);
        // Attested by its id, then revoked: still untested; attested again: it lands.
        let attested = ci
            .attest_tree(tree, &kind("ci"), Some("green"), None, None)
            .await
            .unwrap();
        assert_eq!(attested.subject, Subject::Tree(tree));
        assert_eq!(attested.by, "ci-bot");
        let revoked = ci
            .revoke_tree(tree, &kind("ci"), "ci-bot", None)
            .await
            .unwrap();
        assert!(revoked.revoked.is_some());
        assert!(matches!(
            refused(ada.land(land("w", version, true)).await),
            Refusal::Land(why) if matches!(*why, LandRefusal::Untested { .. })
        ));
        ci.attest_tree(tree, &kind("ci"), None, None, None)
            .await
            .unwrap();
        lands_by_an_agent(&checked, &ada, version, tree).await;
        checked.server.stop().await;
    });
}
