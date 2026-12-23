//! What the daemon holds is served only to a token the server accepted for the repository
//! asked for, lately: not to a token of another repository, not to one the server revoked
//! once the daemon's trust in it ran out.

use std::time::Duration;

use urd_auth::{Op, Repos, Revoked};
use urd_engine::{Error, Transport, TransportKind};
use urd_rpc::{Answer, ObjectsError, Trees};
use urd_store::MemObjects;

use crate::common::{Daemon, Guarded, holds_all, mono, options};
use crate::rpc::trees::{Shape, random_tree};
use crate::rpc::{Scratch, run};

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
        // `mono`, whether it fetches, gets, expands or looks.
        let through = daemon
            .client(&guarded.url("mono"))
            .with_token(&other)
            .objects();
        let into = MemObjects::new();
        assert_eq!(
            kind(through.fetch(made.root, &into, Trees::Auto).await),
            TransportKind::Denied
        );
        let content = *made.contents.keys().next().unwrap();
        assert_eq!(
            answer_kind(through.get(&[content]).await).await,
            TransportKind::Denied
        );
        assert_eq!(
            answer_kind(through.expand(made.root, None, None).await).await,
            TransportKind::Denied
        );
        assert_eq!(kind(through.has(&[content]).await), TransportKind::Denied);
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
            TransportKind::Denied
        );
        // And refs, through the repository's own calls, the same.
        let refs = daemon.client(&guarded.url("mono")).with_token(&other);
        assert!(matches!(
            urd_engine::RepoApi::reference(&refs, &urd_engine::RefName::new("main").unwrap()).await,
            Err(Error::Transport(Transport {
                kind: TransportKind::Denied,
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
