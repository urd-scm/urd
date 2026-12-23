//! The daemon serves its user alone: a call without its secret, or with another, is
//! refused before anything is read; the file that holds the secret is its user's alone; one
//! daemon a folder.

use std::time::Duration;

use urd_auth::Op;
use urd_engine::{Error, RepoApi, Transport, TransportKind};
use urd_env::{Env, Fs, RealEnv};
use urd_node::{Node, NodeError, SECRET_HEADER, UPSTREAM_HEADER};
use urd_rpc::RemoteClient;

use crate::common::{Daemon, Guarded, mono, options};
use crate::rpc::trees::{Shape, random_tree};
use crate::rpc::{Scratch, run};

/// The kind of the failure of a call that failed on its way.
fn kind<T: std::fmt::Debug>(result: Result<T, Error>) -> TransportKind {
    match result {
        Err(Error::Transport(Transport { kind, .. })) => kind,
        other => panic!("not a failure on the way: {other:?}"),
    }
}

#[test]
fn a_call_without_the_secret_or_with_another_is_refused() {
    run(async {
        let scratch = Scratch::new();
        let made = random_tree(41, Shape::default());
        let guarded = Guarded::start(&made).await;
        let token = guarded.token(mono(), Op::Read);
        let daemon = Daemon::start(&guarded.env, &scratch.dir.join("node"), options()).await;
        let origin = format!("http://127.0.0.1:{}", guarded.server.port);
        let at = format!("http://127.0.0.1:{}/mono", daemon.found.port);
        let content = *made.contents.keys().next().unwrap();
        let secrets = [
            None,
            Some("0".repeat(64)),
            Some(format!("{}0", daemon.found.secret.as_str())),
            Some(String::new()),
        ];
        for secret in secrets {
            let upstream = origin.clone();
            let client = RemoteClient::new(&guarded.env, &at)
                .unwrap()
                .with_token(&token)
                .with_headers(move |headers| {
                    headers.insert(UPSTREAM_HEADER, upstream.parse().unwrap());
                    if let Some(secret) = &secret {
                        headers.insert(SECRET_HEADER, secret.parse().unwrap());
                    }
                });
            assert_eq!(
                kind(
                    client
                        .reference(&urd_engine::RefName::new("main").unwrap())
                        .await
                ),
                TransportKind::Unauthenticated
            );
            assert_eq!(
                crate::trust::answer_kind(client.objects().get(&[content]).await).await,
                TransportKind::Unauthenticated
            );
        }
        // With it, the same calls go through.
        daemon
            .client(&guarded.url("mono"))
            .with_token(&token)
            .reference(&urd_engine::RefName::new("main").unwrap())
            .await
            .unwrap();
        assert_eq!(guarded.store.take(), [], "nothing was read for the refused");
        daemon.stop().await;
        guarded.server.stop().await;
    });
}

#[test]
fn an_upstream_that_is_no_origin_is_refused() {
    run(async {
        let scratch = Scratch::new();
        let made = random_tree(42, Shape::default());
        let guarded = Guarded::start(&made).await;
        let daemon = Daemon::start(&guarded.env, &scratch.dir.join("node"), options()).await;
        let at = format!("http://127.0.0.1:{}/mono", daemon.found.port);
        for upstream in ["", "ftp://host", "http://", "http://host/path", "not a url"] {
            let secret = daemon.found.secret.as_str().to_owned();
            let client =
                RemoteClient::new(&guarded.env, &at)
                    .unwrap()
                    .with_headers(move |headers| {
                        headers.insert(SECRET_HEADER, secret.parse().unwrap());
                        if let Ok(value) = upstream.parse() {
                            headers.insert(UPSTREAM_HEADER, value);
                        }
                    });
            let answer = client
                .reference(&urd_engine::RefName::new("main").unwrap())
                .await;
            assert_eq!(kind(answer), TransportKind::Rejected, "{upstream:?}");
        }
        daemon.stop().await;
        guarded.server.stop().await;
    });
}

#[test]
fn the_file_of_the_daemon_is_its_user_s_alone_and_one_daemon_serves_a_folder() {
    run(async {
        let env = RealEnv::new();
        let scratch = Scratch::new();
        let dir = scratch.dir.join("node");
        let daemon = Daemon::start(&env, &dir, options()).await;
        assert_eq!(daemon.found.secret.as_str().len(), 64);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            #[allow(clippy::disallowed_methods, reason = "a test reads the mode of a file")]
            let mode = std::fs::metadata(dir.join(urd_node::DAEMON_FILE))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0, "{mode:o}");
        }
        match Node::open(env.clone(), &dir, options()).await {
            Err(NodeError::Running { .. }) => {}
            other => panic!("a second daemon: {:?}", other.map(|_| ())),
        }
        daemon.stop().await;
        // Stopped, it says so: its file is gone, and nothing is found.
        assert!(env.fs().metadata(&dir.join(urd_node::DAEMON_FILE)).is_err());
        assert!(urd_node::find(&env, &dir).await.unwrap().is_none());
        // A file a daemon left behind, as after a crash, finds nothing: no daemon holds
        // the folder.
        let left = format!(
            "{}\nport 1\nsecret {}\n",
            urd_node::DAEMON_MARK,
            "a".repeat(64)
        );
        write(&env, &dir.join(urd_node::DAEMON_FILE), left.as_bytes());
        assert!(urd_node::find(&env, &dir).await.unwrap().is_none());
        // And a new daemon starts over it.
        let again = Daemon::start(&env, &dir, options()).await;
        assert_ne!(again.found.port, 1);
        again.stop().await;
        tokio::time::sleep(Duration::from_millis(1)).await;
    });
}

/// Writes the file `path` whole.
fn write(env: &RealEnv, path: &std::path::Path, bytes: &[u8]) {
    use urd_env::{File as _, OpenOptions};
    let file = env
        .fs()
        .open(
            path,
            &OpenOptions {
                truncate: true,
                ..OpenOptions::create()
            },
        )
        .unwrap();
    file.write_all_at(bytes, 0).unwrap();
}
