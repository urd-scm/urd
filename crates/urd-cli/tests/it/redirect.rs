//! `urd redirect`, where no daemon answers: refused in a materialized working copy, as
//! redirections are of virtual ones; and in a virtual one, a path outside the working copy,
//! its top and `.urd` are refused before the daemon is asked, which is needed for the rest.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::path::Path;

use serde_json::{Value, json};
use support::{Ran, in_sim, init, mkdir, no_vars, urd, write};
use urd_cli::Exit;

/// The document of the failure that `ran` gave, with its exit code `exit`.
fn failure(ran: &Ran, exit: Exit) -> Value {
    assert_eq!(ran.exit, exit, "{ran:?}");
    serde_json::from_str(&ran.out).unwrap_or_else(|error| panic!("{error}: {ran:?}"))
}

#[test]
fn redirect_in_a_materialized_working_copy_is_refused() {
    in_sim(|env| async move {
        let w = Path::new("/w");
        init(&env, w).await;
        mkdir(&env, &w.join("sub")).await;
        for line in [
            &["redirect", "list", "--json"][..],
            &["redirect", "add", "target", "--json"],
            &["redirect", "remove", "target", "--json"],
        ] {
            let ran = urd(&env, &w.join("sub"), &no_vars(), line).await;
            let failure = failure(&ran, Exit::Error);
            assert_eq!(failure["code"], "not-a-repository", "{ran:?}");
            assert_eq!(
                failure["details"],
                json!({"start": "/w", "from": "redirect"}),
                "{ran:?}"
            );
        }
        let ran = urd(&env, w, &no_vars(), &["redirect", "list"]).await;
        assert_eq!(
            ran.err,
            "urd: /w is no virtual working copy\nhint: `urd redirect` serves a path of a \
             working copy that `urd clone` mounted from a folder on the local disk: a \
             materialized one is on the local disk already\n"
        );
    });
}

#[test]
fn redirect_in_a_virtual_working_copy_checks_its_path_before_asking_the_daemon() {
    in_sim(|env| async move {
        // What the daemon whose folder is `/node` shows at the top of a mount: no daemon runs
        // there.
        let v = Path::new("/v");
        let mount = r#"{"schema":"urd.mount.v1","workspace":"0123456789abcdef","url":"http://127.0.0.1:1/mono","node":"/node"}"#;
        write(&env, &v.join(".urd").join("mount"), mount.as_bytes()).await;
        mkdir(&env, &v.join("sub")).await;
        let sub = v.join("sub");
        let ran = urd(
            &env,
            &sub,
            &no_vars(),
            &["redirect", "add", "../.urd/x", "--json"],
        )
        .await;
        let refused = failure(&ran, Exit::Error);
        assert_eq!(refused["code"], "redirect-refused", "{ran:?}");
        assert_eq!(
            refused["details"],
            json!({"path": ".urd/x", "reason": "reserved", "other": null})
        );
        for (path, value) in [("../..", "../.."), ("..", "..")] {
            let ran = urd(&env, &sub, &no_vars(), &["redirect", "add", path, "--json"]).await;
            let usage = failure(&ran, Exit::Error);
            assert_eq!(usage["code"], "usage", "{ran:?}");
            assert_eq!(usage["details"]["value"], value, "{ran:?}");
        }
        // The rest needs the daemon.
        for line in [
            &["redirect", "add", "target", "--json"][..],
            &["redirect", "remove", "target", "--json"],
            &["redirect", "list", "--json"],
        ] {
            let ran = urd(&env, &sub, &no_vars(), line).await;
            let failure = failure(&ran, Exit::Error);
            assert_eq!(failure["code"], "no-daemon", "{ran:?}");
            assert_eq!(failure["details"]["dir"], "/node", "{ran:?}");
        }
    });
}
