//! Attestations on a server: each the user's of the token that made it, whatever name the
//! person configured; made by any token that reads; listed by `urd attestations` and
//! `urd show`; revoked by their author, or with a token that administers the repository.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;

use serde_json::Value;
use urd_auth::{Op, Token};
use urd_cli::Exit;
use urd_env::Env;

use super::common::{ok, on_loopback, person, urd, urd_in};
use super::server::token_of;
use crate::support::{mkdir, write};

/// A person's variables.
type Vars = BTreeMap<String, OsString>;

/// Keeps `token` for the server of `url`, in the configuration `vars` names.
async fn login<E: Env>(env: &E, cwd: &Path, vars: &Vars, url: &str, token: &Token) {
    let ran = urd_in(
        env,
        cwd,
        vars,
        &["login", url, "--token"],
        token.as_str().as_bytes(),
    )
    .await;
    assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
}

/// The document `json`.
fn doc(json: &str) -> Value {
    serde_json::from_str(json).unwrap_or_else(|error| panic!("{error}: {json}"))
}

/// The variables of `user`, whose configuration is under `root`, with a token of the server
/// that allows `op` kept for `url`.
async fn logged_in<E: Env>(
    env: &E,
    root: &Path,
    dir: &Path,
    url: &str,
    user: &str,
    op: Op,
) -> Vars {
    let vars = person(&root.join(user), false);
    let token = token_of(env, dir, user, op).await;
    login(env, root, &vars, url, &token).await;
    vars
}

#[test]
fn an_attestation_on_a_server_is_the_token_users_and_revoked_by_them_or_an_admin() {
    on_loopback(|env, root, server| async move {
        let url = server.url();
        mkdir(&env, &root).await;
        let ada = logged_in(&env, &root, &server.dir, &url, "ada", Op::Write).await;
        let bob = logged_in(&env, &root, &server.dir, &url, "bob", Op::Read).await;
        let ci = logged_in(&env, &root, &server.dir, &url, "ci", Op::Read).await;
        let grace = logged_in(&env, &root, &server.dir, &url, "grace", Op::Admin).await;
        let p = root.join("p");
        mkdir(&env, &p).await;
        ok(&env, &p, &ada, &["init"]).await;
        write(&env, &p.join("src").join("lib.rs"), b"pub fn one() {}\n").await;
        ok(&env, &p, &ada, &["commit", "-m", "one"]).await;
        ok(&env, &p, &ada, &["remote", "add", "origin", &url]).await;
        ok(&env, &p, &ada, &["publish"]).await;

        // A reader approves: the author is the token's user, not the configured name.
        let made = doc(&ok(&env, &p, &bob, &["attest", "@", "--json"]).await);
        assert_eq!(made["attestation"]["by"], "bob", "{made}");
        assert_eq!(made["attestation"]["about"], "change", "{made}");
        let passed = ["attest", "@", "--tree", "--kind", "ci/linux", "--json"];
        let passed = doc(&ok(&env, &p, &ci, &passed).await);
        assert_eq!(passed["attestation"]["by"], "ci", "{passed}");

        // Listed for any reader, and by `urd show`.
        let listed = doc(&ok(&env, &p, &ada, &["attestations", "--json"]).await);
        assert_eq!(listed["of_change"][0]["by"], "bob", "{listed}");
        assert_eq!(listed["of_tree"][0]["by"], "ci", "{listed}");
        let shown = doc(&ok(&env, &p, &ada, &["show", "--json"]).await);
        assert_eq!(shown["attestations"]["of_change"], listed["of_change"]);
        assert_eq!(shown["attestations"]["patch"], listed["patch"]);
        let text = ok(&env, &p, &ada, &["show"]).await;
        assert!(text.contains("attestations of the change"), "{text}");

        // A writer is no admin: another's attestation is not theirs to revoke.
        let revoke = ["attest", "--revoke", "@", "--by", "bob", "--json"];
        let ran = urd(&env, &p, &ada, &revoke).await;
        assert_ne!(ran.exit, Exit::Ok, "{ran:?}");
        assert_eq!(doc(&ran.out)["code"], "denied", "{ran:?}");
        // Its author revokes it, named as the caller.
        let revoked = doc(&ok(&env, &p, &bob, &["attest", "--revoke", "@", "--json"]).await);
        assert_eq!(revoked["attestation"]["revoked"]["by"], "bob", "{revoked}");
        // An admin revokes any.
        let revoke = [
            "attest", "--revoke", "@", "--tree", "--kind", "ci/linux", "--by", "ci", "--json",
        ];
        let revoked = doc(&ok(&env, &p, &grace, &revoke).await);
        assert_eq!(revoked["attestation"]["by"], "ci", "{revoked}");
        assert_eq!(
            revoked["attestation"]["revoked"]["by"], "grace",
            "{revoked}"
        );
        let listed = doc(&ok(&env, &p, &bob, &["attestations", "--json"]).await);
        assert_eq!(listed["of_change"][0]["state"], "revoked", "{listed}");
        assert_eq!(listed["of_tree"][0]["state"], "revoked", "{listed}");
        server.stop().await;
    });
}
