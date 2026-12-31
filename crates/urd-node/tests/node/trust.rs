//! What the daemon holds is served only to a token the server accepted for the repository
//! asked for, lately: not to a token of another repository, not to one the server revoked
//! once the daemon's trust in it ran out.

use std::time::Duration;

use urd_auth::{Op, Repos, Revoked};
use urd_engine::{Error, Transport, TransportKind};
use urd_rpc::{Answer, ObjectsError, Trees};
use urd_store::MemObjects;

use crate::common::{Daemon, Guarded, holds_all, mono, options, until};
use crate::rpc::trees::{Shape, random_tree};
use crate::rpc::{Scratch, changeset, content, encoded, path, run, write};

/// The kind of the failure of a call of objects that failed on its way.
fn kind<T: std::fmt::Debug>(result: Result<T, ObjectsError>) -> TransportKind {
    match result {
        Err(ObjectsError::Remote(Error::Transport(Transport { kind, .. }))) => kind,
        other => panic!("not a failure on the way: {other:?}"),
    }
}

/// The kind of the failure of a call whose answer is a stream: a server says it at the start
/// of the answer or in its first part, as its protocol does.
pub(crate) async fn answer_kind(answer: Result<Answer, ObjectsError>) -> TransportKind {
    match answer {
        Ok(mut answer) => kind(answer.next().await),
        Err(error) => kind::<()>(Err(error)),
    }
}

#[test]
fn what_the_daemon_holds_is_refused_to_a_token_of_another_repository() {
    run(async {
        let scratch = Scratch::new();
        let made = random_tree(31, Shape::default());
        let guarded = Guarded::start(&made).await;
        let daemon = Daemon::start(&guarded.env, &scratch.dir.join("node"), options()).await;
        let good = guarded.token(mono(), Op::Read);
        let other = guarded.token(Repos::One("other".to_owned()), Op::Read);
        let into = MemObjects::new();
        daemon
            .client(&guarded.url("mono"))
            .with_token(&good)
            .objects()
            .fetch(made.root, &into, Trees::Auto)
            .await
            .unwrap();
        holds_all(&into, &made).await;
        let read = guarded.store.take().len();
        assert_eq!(read, made.objects.len());
        // The daemon holds every object now: a token of `other` gets none of them from
        // `mono`, whether it fetches, gets, expands or looks; it is answered as for a
        // repository that is not there, as the server answers it.
        let through = daemon
            .client(&guarded.url("mono"))
            .with_token(&other)
            .objects();
        let into = MemObjects::new();
        assert_eq!(
            kind(through.fetch(made.root, &into, Trees::Auto).await),
            TransportKind::NoRepository
        );
        let content = *made.contents.keys().next().unwrap();
        assert_eq!(
            answer_kind(through.get(&[content]).await).await,
            TransportKind::NoRepository
        );
        assert_eq!(
            answer_kind(through.expand(made.root, None, None).await).await,
            TransportKind::NoRepository
        );
        assert_eq!(
            kind(through.has(&[content]).await),
            TransportKind::NoRepository
        );
        // Nor does a call with no token, or one of `mono` named as `other`.
        let bare = daemon.client(&guarded.url("mono")).objects();
        assert_eq!(
            answer_kind(bare.get(&[content]).await).await,
            TransportKind::Unauthenticated
        );
        let named = daemon
            .client(&guarded.url("other"))
            .with_token(&good)
            .objects();
        assert_eq!(
            answer_kind(named.get(&[content]).await).await,
            TransportKind::NoRepository
        );
        // And refs, through the repository's own calls, the same.
        let refs = daemon.client(&guarded.url("mono")).with_token(&other);
        assert!(matches!(
            urd_engine::RepoApi::reference(&refs, &urd_engine::RefName::new("main").unwrap()).await,
            Err(Error::Transport(Transport {
                kind: TransportKind::NoRepository,
                ..
            }))
        ));
        assert_eq!(guarded.store.take(), [], "nothing read upstream");
        daemon.stop().await;
        guarded.server.stop().await;
    });
}

#[test]
fn what_the_daemon_holds_is_refused_to_a_revoked_token_once_its_trust_ran_out() {
    run(async {
        let scratch = Scratch::new();
        let made = random_tree(32, Shape::default());
        let guarded = Guarded::start(&made).await;
        let trust = Duration::from_millis(300);
        let daemon = Daemon::start(
            &guarded.env,
            &scratch.dir.join("node"),
            options().with_trust(trust),
        )
        .await;
        let token = guarded.token(mono(), Op::Read);
        let objects = daemon
            .client(&guarded.url("mono"))
            .with_token(&token)
            .objects();
        let into = MemObjects::new();
        objects.fetch(made.root, &into, Trees::Auto).await.unwrap();
        let content = *made.contents.keys().next().unwrap();
        guarded
            .verifier
            .revoke(Revoked::none().with(&token.ids().unwrap()[0]).unwrap());
        // Asked of the server, the token is refused at once.
        let direct = guarded
            .server
            .client(&guarded.env, "mono")
            .with_token(&token)
            .objects();
        assert_eq!(
            answer_kind(direct.get(&[content]).await).await,
            TransportKind::Unauthenticated
        );
        // The daemon trusted it a moment ago, and serves what it holds until the trust
        // runs out; then it asks the server again, which refuses.
        tokio::time::sleep(trust + Duration::from_millis(100)).await;
        assert_eq!(
            answer_kind(objects.get(&[content]).await).await,
            TransportKind::Unauthenticated
        );
        let into = MemObjects::new();
        assert_eq!(
            kind(objects.fetch(made.root, &into, Trees::Auto).await),
            TransportKind::Unauthenticated
        );
        daemon.stop().await;
        guarded.server.stop().await;
    });
}

#[test]
fn a_token_is_trusted_once_the_server_accepted_it_until_the_server_refuses_it() {
    run(async {
        let scratch = Scratch::new();
        let made = random_tree(33, Shape::default());
        let guarded = Guarded::start(&made).await;
        let daemon = Daemon::start(&guarded.env, &scratch.dir.join("node"), options()).await;
        let token = guarded.token(mono(), Op::Read);
        let objects = daemon
            .client(&guarded.url("mono"))
            .with_token(&token)
            .objects();
        let into = MemObjects::new();
        objects.fetch(made.root, &into, Trees::Auto).await.unwrap();
        let content = *made.contents.keys().next().unwrap();
        // The server refuses a call for what it asks, not for the token: the daemon goes on
        // trusting it.
        let nope = urd_store::Namespace::Region(urd_store::RegionId::new("nope").unwrap());
        assert!(matches!(
            objects.has_in(&nope, &[content]).await,
            Err(ObjectsError::Remote(Error::Refused(_)))
        ));
        guarded
            .verifier
            .revoke(Revoked::none().with(&token.ids().unwrap()[0]).unwrap());
        // Revoked on the server, the token is still trusted by the daemon, which accepted
        // it a moment ago: what the daemon holds is served from there.
        assert_eq!(given(objects.get(&[content]).await).await, [content]);
        // Until the server refuses it, which the daemon hears on a call it relays.
        assert_eq!(
            kind(objects.has(&[content]).await),
            TransportKind::Unauthenticated
        );
        assert_eq!(
            answer_kind(objects.get(&[content]).await).await,
            TransportKind::Unauthenticated
        );
        assert_eq!(guarded.store.take().len(), made.objects.len());
        daemon.stop().await;
        guarded.server.stop().await;
    });
}

/// The ids given in the answer of a `Get`, read to its end.
async fn given(answer: Result<Answer, ObjectsError>) -> Vec<urd_types::Hash> {
    let mut answer = answer.unwrap();
    let mut ids = Vec::new();
    while let Some(part) = answer.next().await.unwrap() {
        assert_eq!(part.missing, []);
        ids.extend(part.objects.iter().map(|object| object.id));
    }
    ids
}

#[test]
fn what_the_daemon_keeps_of_the_calls_of_a_repository_is_refused_to_a_token_of_another() {
    use urd_engine::{Moves, RefName, RefRules, RepoApi as _};
    run(async {
        let scratch = Scratch::new();
        let made = random_tree(34, Shape::default());
        let guarded = Guarded::start(&made).await;
        // A changeset of `mono`, and a ref at it.
        let engine = &guarded.mono.engine;
        engine.put_contents(vec![content(1)]).await.unwrap();
        let (bytes, head) = encoded(&changeset(
            &[],
            [(path("a"), write(&content(1)))].into(),
            1_767_225_600_000,
        ));
        engine.put_changesets(vec![bytes]).await.unwrap();
        let release = RefName::new("release").unwrap();
        let anywhere = RefRules {
            moves: Moves::Anywhere,
            ..RefRules::default()
        };
        engine.make_ref(&release, head, anywhere).await.unwrap();
        let daemon = Daemon::start(&guarded.env, &scratch.dir.join("node"), options()).await;

        // A token of `mono` reads them through the daemon, which keeps the changeset and
        // its root tree, and watches the refs.
        let good = daemon
            .client(&guarded.url("mono"))
            .with_token(&guarded.token(mono(), Op::Read));
        let changesets = good.changesets(&[head]).await.unwrap();
        assert!(changesets[0].is_some());
        good.root_tree(head).await.unwrap();
        assert!(good.reference(&release).await.unwrap().is_some());
        let origin = format!("http://127.0.0.1:{}", guarded.server.port);
        assert!(
            until(Duration::from_secs(10), || async {
                daemon.view.refs(&origin, "mono").is_some()
            })
            .await
        );

        // A token of `other` gets none of it from `mono`.
        let other = daemon
            .client(&guarded.url("mono"))
            .with_token(&guarded.token(Repos::One("other".to_owned()), Op::Read));
        let denied = |result: Result<String, Error>| {
            assert!(
                matches!(
                    &result,
                    Err(Error::Transport(Transport {
                        kind: TransportKind::NoRepository,
                        ..
                    }))
                ),
                "{result:?}"
            );
        };
        denied(
            other
                .changesets(&[head])
                .await
                .map(|found| format!("{found:?}")),
        );
        denied(other.root_tree(head).await.map(|tree| format!("{tree:?}")));
        denied(
            other
                .reference(&release)
                .await
                .map(|found| format!("{found:?}")),
        );
        denied(other.refs(None, 10).await.map(|page| format!("{page:?}")));
        daemon.stop().await;
        guarded.server.stop().await;
    });
}
