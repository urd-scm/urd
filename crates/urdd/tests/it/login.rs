//! Signing in with an SSH key: a challenge, signed, gives a token of the user's rights
//! within the key's scope; a challenge serves once, for its user, its key and its address;
//! every refusal that depends on the server's users looks the same, and waits; the users
//! changed by a command hold from the next sign-in; a server gives challenges only for its
//! own addresses, and none when it knows none; and the real `ssh-keygen` signs in.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::collections::BTreeSet;
use std::time::{Duration, UNIX_EPOCH};

use common::keys::{TestKey, login_message};
use common::signin::{add_key, challenge, failure, sign_in, sign_in_with};
use common::{Running, folder_with, raw, run};
use urd_auth::{Call, Op, Repos, Rights, Target, Verifier};
use urd_engine::TransportKind;
use urd_env::{Env as _, Fs as _, RealEnv};
use urdd::config::Login;
use urdd::users::{self, Access};
use urdd::{Config, Server, folder, tokens};

fn scope(repos: &[&str]) -> BTreeSet<String> {
    repos.iter().map(|repo| (*repo).to_owned()).collect()
}

/// A data folder with the user ada, who holds `key` with the scope `key_scope`, may write
/// `mono` and read every repository; served.
async fn served_with(
    config: &Config,
    key: &TestKey,
    key_scope: &[&str],
) -> (common::Scratch, std::path::PathBuf, Running) {
    let env = RealEnv::new();
    let (scratch, dir) = folder_with(config, &["mono", "docs"]).await;
    users::add(&env, &dir, "ada", "urdd").await.unwrap();
    users::add_key(
        &env,
        &dir,
        "ada",
        &key.line(),
        scope(key_scope),
        None,
        "urdd",
    )
    .await
    .unwrap();
    users::grant(&env, &dir, "ada", "mono", Access::Op(Op::Write), "urdd")
        .await
        .unwrap();
    users::grant(&env, &dir, "ada", "*", Access::Op(Op::Read), "urdd")
        .await
        .unwrap();
    let running = Running::start_known(&dir).await;
    (scratch, dir, running)
}

/// A checker of the tokens of the server of `dir`, which reads its users as their files
/// hold them now; and the repositories of the folder, by which it finds those of calls.
struct Checker {
    verifier: Verifier,
    registry: urdd::registry::Registry,
}

impl Checker {
    /// The check of `token` for `call`, its repository found as the server finds it.
    fn check(&self, token: &str, call: &Call<'_>) -> Result<urd_auth::Caller, urd_auth::Refusal> {
        let mut id = String::new();
        let target = common::found(&self.registry, call.target, &mut id);
        let call = Call {
            target,
            op: call.op,
        };
        self.verifier.check(token, &call, RealEnv::new().now())
    }
}

/// The checker of the tokens of the server of `dir`.
async fn verifier(dir: &std::path::Path) -> Checker {
    let env = RealEnv::new();
    let roster = urdd::roster::Roster::load(&env, dir).await.unwrap();
    Checker {
        verifier: Verifier::new(tokens::public_key(&env, dir).await.unwrap()).with_people(roster),
        registry: urdd::registry::Registry::load(&env, dir).await.unwrap(),
    }
}

fn allows(checker: &Checker, token: &str, target: Target<'_>, op: Op) -> bool {
    checker.check(token, &Call { target, op }).is_ok()
}

/// The answer to `Auth/<method>`, its request the JSON `body`, sent over HTTP/1.1 to
/// `port` of the loopback as if the server were called by the address `host`.
async fn call_as(port: u16, host: &str, method: &str, body: &str) -> String {
    let request = format!(
        "POST /urd.auth.v1.Auth/{method} HTTP/1.1\r\nhost: {host}\r\n\
         content-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    raw(port, request.as_bytes(), Duration::from_secs(10)).await
}

/// The JSON of a request of a challenge for ada and `key`.
fn challenge_body(key: &TestKey) -> String {
    format!("{{\"user\":\"ada\",\"publicKey\":\"{}\"}}", key.line())
}

fn millis_now() -> i64 {
    i64::try_from(
        RealEnv::new()
            .now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

#[test]
fn a_key_of_the_user_signs_in_and_its_token_carries_the_users_rights() {
    run(async {
        let key = TestKey::new(1, "ada@laptop");
        let (_scratch, dir, running) = served_with(&Config::default(), &key, &["*"]).await;
        let client = running.bare_client("mono");
        let given = challenge(&client, "ada", &key.line()).await.unwrap();
        assert_eq!(given.challenge.len(), 32);
        assert_eq!(given.address, format!("127.0.0.1:{}", running.port));
        let left = given.expires - millis_now();
        assert!((55_000..=61_000).contains(&left), "{left}");
        let again = challenge(&client, "ada", &key.line()).await.unwrap();
        assert_ne!(again.challenge, given.challenge);

        let signature = key.sign(
            "urd-login",
            &login_message(&given.address, "ada", &given.challenge),
        );
        let signed = sign_in_with(&client, "ada", &given.challenge, &signature)
            .await
            .unwrap();
        assert_eq!(signed.fingerprint, key.fingerprint());
        let left = signed.expires - millis_now();
        assert!(
            (8 * 3_600_000 - 5_000..=8 * 3_600_000 + 1_000).contains(&left),
            "{left}"
        );
        let verifier = verifier(&dir).await;
        let token = signed.token.as_str();
        assert_eq!(
            verifier
                .check(
                    token,
                    &Call {
                        target: Target::Repo("mono"),
                        op: Op::Write
                    },
                )
                .unwrap()
                .user,
            "ada"
        );
        assert!(allows(&verifier, token, Target::Repo("docs"), Op::Read));
        assert!(!allows(&verifier, token, Target::Repo("docs"), Op::Write));
        assert!(!allows(&verifier, token, Target::Server, Op::Admin));
        // The token serves its calls: it reads `docs`, as ada.
        let reader = running
            .bare_client("docs")
            .with_token(&token.parse().unwrap());
        assert_eq!(
            urd_engine::RepoApi::caller(&reader)
                .await
                .unwrap()
                .as_deref(),
            Some("ada")
        );
    });
}

#[test]
fn a_key_with_a_scope_signs_in_to_its_repositories_alone() {
    run(async {
        let key = TestKey::new(2, "ci");
        let (_scratch, dir, running) = served_with(&Config::default(), &key, &["mono"]).await;
        let env = RealEnv::new();
        users::grant(&env, &dir, "ada", "*", Access::Op(Op::Admin), "urdd")
            .await
            .unwrap();
        users::grant(&env, &dir, "ada", "*", Access::Users, "urdd")
            .await
            .unwrap();
        let client = running.bare_client("mono");
        let signed = sign_in(&client, "ada", &key).await.unwrap();
        let verifier = verifier(&dir).await;
        let token = signed.token.as_str();
        assert!(allows(&verifier, token, Target::Repo("mono"), Op::Admin));
        assert!(!allows(&verifier, token, Target::Repo("docs"), Op::Read));
        assert!(!allows(&verifier, token, Target::Server, Op::Admin));
        let (_, managed) = verifier.verifier.users_of(token, env.now()).unwrap();
        let mono = verifier.registry.id_of("mono").unwrap().to_string();
        assert_eq!(managed, [Repos::of_id(&mono, "mono")]);
    });
}

#[test]
fn a_challenge_serves_once_for_its_user_its_key_and_its_address() {
    run(async {
        let key = TestKey::new(1, "ada@laptop");
        let (_scratch, _dir, running) = served_with(&Config::default(), &key, &["*"]).await;
        let client = running.bare_client("mono");
        let refused = |result| {
            let (kind, text) = failure(result);
            assert_eq!(kind, TransportKind::Unauthenticated, "{text}");
            text
        };

        // Used once, whatever follows.
        let given = challenge(&client, "ada", &key.line()).await.unwrap();
        let message = login_message(&given.address, "ada", &given.challenge);
        let signature = key.sign("urd-login", &message);
        sign_in_with(&client, "ada", &given.challenge, &signature)
            .await
            .unwrap();
        refused(sign_in_with(&client, "ada", &given.challenge, &signature).await);

        // For its user alone.
        let given = challenge(&client, "ada", &key.line()).await.unwrap();
        let message = login_message(&given.address, "bob", &given.challenge);
        refused(
            sign_in_with(
                &client,
                "bob",
                &given.challenge,
                &key.sign("urd-login", &message),
            )
            .await,
        );
        // Used up by the attempt of another user's name: no longer good for ada either.
        let message = login_message(&given.address, "ada", &given.challenge);
        let text = refused(
            sign_in_with(
                &client,
                "ada",
                &given.challenge,
                &key.sign("urd-login", &message),
            )
            .await,
        );
        assert!(text.contains("challenge"), "{text}");

        // Signed by its key alone.
        let other = TestKey::new(9, "not ada's");
        let given = challenge(&client, "ada", &key.line()).await.unwrap();
        let message = login_message(&given.address, "ada", &given.challenge);
        let text = refused(
            sign_in_with(
                &client,
                "ada",
                &given.challenge,
                &other.sign("urd-login", &message),
            )
            .await,
        );
        assert!(text.contains("key of the challenge"), "{text}");

        // Of its own bytes: another address, another challenge.
        for message in [
            login_message("evil.example:7700", "ada", &[0; 32]),
            login_message("127.0.0.1:1", "ada", &[0; 32]),
            b"urd-login v1".to_vec(),
        ] {
            let given = challenge(&client, "ada", &key.line()).await.unwrap();
            refused(
                sign_in_with(
                    &client,
                    "ada",
                    &given.challenge,
                    &key.sign("urd-login", &message),
                )
                .await,
            );
        }

        // In its namespace, and a signature that reads: said as they are.
        let given = challenge(&client, "ada", &key.line()).await.unwrap();
        let message = login_message(&given.address, "ada", &given.challenge);
        let (kind, text) = failure(
            sign_in_with(&client, "ada", &given.challenge, &key.sign("git", &message)).await,
        );
        assert_eq!(kind, TransportKind::Rejected, "{text}");
        assert!(
            text.contains("invalid_argument") && text.contains("wrong-namespace"),
            "{text}"
        );
        let given = challenge(&client, "ada", &key.line()).await.unwrap();
        let (kind, text) =
            failure(sign_in_with(&client, "ada", &given.challenge, "not a signature").await);
        assert_eq!(kind, TransportKind::Rejected, "{text}");
        assert!(text.contains("malformed"), "{text}");
        // A challenge never given.
        refused(sign_in_with(&client, "ada", &[7; 32], &signature).await);
    });
}

#[test]
fn a_refusal_that_depends_on_the_users_looks_the_same_and_waits() {
    run(async {
        let key = TestKey::new(1, "ada@laptop");
        let (_scratch, _dir, running) = served_with(&Config::default(), &key, &["*"]).await;
        let client = running.bare_client("mono");
        let stranger = TestKey::new(3, "stranger");
        let mut texts = Vec::new();
        // A key ada does not hold; a user that does not exist; each signed well.
        for (user, key) in [("ada", &stranger), ("nobody", &key)] {
            let started = tokio::time::Instant::now();
            let (kind, text) = failure(sign_in(&client, user, key).await);
            assert_eq!(kind, TransportKind::Unauthenticated, "{text}");
            assert!(started.elapsed() >= Duration::from_millis(200));
            texts.push(text);
        }
        assert_eq!(texts[0], texts[1]);
    });
}

#[test]
fn a_challenge_is_given_for_anyone_but_for_keys_of_the_types_accepted() {
    run(async {
        let key = TestKey::new(1, "ada@laptop");
        let (_scratch, _dir, running) = served_with(&Config::default(), &key, &["*"]).await;
        let client = running.bare_client("mono");
        challenge(&client, "nobody", &key.line()).await.unwrap();
        let rsa = "ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAABAQC7 x";
        let (kind, text) = failure(challenge(&client, "ada", rsa).await);
        assert_eq!(kind, TransportKind::Rejected, "{text}");
        assert!(
            text.contains("unsupported-key") && text.contains("ssh-ed25519"),
            "{text}"
        );
        for (user, line) in [("Ada", key.line()), ("ada", "ssh-ed25519 AAAA".to_owned())] {
            let (kind, text) = failure(challenge(&client, user, &line).await);
            assert_eq!(kind, TransportKind::Rejected, "{text}");
            assert!(text.contains("invalid_argument"), "{text}");
        }
    });
}

#[test]
fn the_challenges_of_a_user_are_bounded_the_oldest_dropped() {
    run(async {
        let key = TestKey::new(1, "ada@laptop");
        let (_scratch, _dir, running) = served_with(&Config::default(), &key, &["*"]).await;
        let client = running.bare_client("mono");
        let mut given = Vec::new();
        for _ in 0..9 {
            given.push(challenge(&client, "ada", &key.line()).await.unwrap());
        }
        let sign = |given: &urd_proto::auth::v1::ChallengeResponse| {
            key.sign(
                "urd-login",
                &login_message(&given.address, "ada", &given.challenge),
            )
        };
        let (kind, _) =
            failure(sign_in_with(&client, "ada", &given[0].challenge, &sign(&given[0])).await);
        assert_eq!(kind, TransportKind::Unauthenticated);
        for given in &given[1..] {
            sign_in_with(&client, "ada", &given.challenge, &sign(given))
                .await
                .unwrap();
        }
    });
}

#[test]
fn sign_ins_past_the_rate_wait_for_the_next_second() {
    run(async {
        let config = Config {
            login: Login {
                per_second: 4,
                ..Login::default()
            },
            ..Config::default()
        };
        let key = TestKey::new(1, "ada@laptop");
        let (_scratch, _dir, running) = served_with(&config, &key, &["*"]).await;
        let client = running.bare_client("mono");
        let mut refused = 0;
        for _ in 0..12 {
            if let Err(error) = challenge(&client, "ada", &key.line()).await {
                let (kind, text) = failure::<()>(Err(error));
                assert_eq!(kind, TransportKind::Rejected, "{text}");
                assert!(text.contains("resource_exhausted"), "{text}");
                refused += 1;
            }
        }
        assert!(refused >= 4, "{refused}");
    });
}

#[test]
fn the_users_a_command_changes_hold_from_the_next_sign_in() {
    run(async {
        let key = TestKey::new(1, "ada@laptop");
        let (_scratch, dir, running) = served_with(&Config::default(), &key, &["*"]).await;
        let env = RealEnv::new();
        let client = running.bare_client("mono");
        let token = sign_in(&client, "ada", &key).await.unwrap().token;
        let docs = Target::Repo("docs");
        assert!(!allows(&verifier(&dir).await, &token, docs, Op::Write));
        users::grant(&env, &dir, "ada", "docs", Access::Op(Op::Write), "urdd")
            .await
            .unwrap();
        let token = sign_in(&client, "ada", &key).await.unwrap().token;
        assert!(allows(&verifier(&dir).await, &token, docs, Op::Write));
        users::remove_key(&env, &dir, "ada", &key.fingerprint(), "urdd")
            .await
            .unwrap();
        let (kind, _) = failure(sign_in(&client, "ada", &key).await);
        assert_eq!(kind, TransportKind::Unauthenticated);
    });
}

#[test]
fn a_server_known_by_its_addresses_gives_no_challenge_for_another() {
    run(async {
        let config = Config {
            login: Login {
                addresses: vec!["real.example:7700".to_owned()],
                ..Login::default()
            },
            ..Config::default()
        };
        let key = TestKey::new(1, "ada@laptop");
        let (_scratch, _dir, running) = served_with(&config, &key, &["*"]).await;
        let body = challenge_body(&key);
        let real = call_as(running.port, "real.example:7700", "Challenge", &body).await;
        assert!(real.starts_with("HTTP/1.1 200"), "{real}");
        assert!(real.contains("\"address\":\"real.example:7700\""), "{real}");
        // A server in the middle that passes its own address for this one's gets no
        // challenge to relay, nor a sign-in.
        let evil = call_as(running.port, "evil.example:7700", "Challenge", &body).await;
        assert!(
            evil.contains("permission_denied") && evil.contains("real.example:7700"),
            "{evil}"
        );
        let signing = "{\"user\":\"ada\",\"challenge\":\"AAAA\",\"signature\":\"x\"}";
        let evil = call_as(running.port, "evil.example:7700", "SignIn", signing).await;
        assert!(evil.contains("permission_denied"), "{evil}");
        // Nor a client that calls it by another address, as 127.0.0.1.
        let (kind, text) =
            failure(challenge(&running.bare_client("mono"), "ada", &key.line()).await);
        assert_eq!(kind, TransportKind::Denied, "{text}");
        assert!(text.contains("real.example:7700"), "{text}");
    });
}

#[test]
fn a_server_that_knows_no_address_of_its_own_takes_no_sign_in() {
    run(async {
        let env = RealEnv::new();
        let key = TestKey::new(1, "ada@laptop");
        // No `[login] addresses`, and no certificate whose names would give them.
        let (_scratch, dir) = folder_with(&Config::default(), &["mono"]).await;
        users::add(&env, &dir, "ada", "urdd").await.unwrap();
        users::add_key(&env, &dir, "ada", &key.line(), scope(&["*"]), None, "urdd")
            .await
            .unwrap();
        let running = Running::start(&dir).await;
        let off =
            |text: &str| text.contains("failed_precondition") && text.contains("[login] addresses");
        let client = running.bare_client("mono");
        let (kind, text) = failure(challenge(&client, "ada", &key.line()).await);
        assert_eq!(kind, TransportKind::Rejected, "{text}");
        assert!(off(&text), "{text}");
        let (kind, text) = failure(sign_in_with(&client, "ada", &[0; 32], "x").await);
        assert_eq!(kind, TransportKind::Rejected, "{text}");
        assert!(off(&text), "{text}");
        // Whatever address the call names.
        for host in ["127.0.0.1", "real.example:7700"] {
            let answer = call_as(running.port, host, "Challenge", &challenge_body(&key)).await;
            assert!(off(&answer), "{host}: {answer}");
        }
        // Nor does the service of users take a proof.
        let token = folder::read_key(&env, &dir)
            .await
            .unwrap()
            .mint_rights(
                &env,
                &Rights {
                    user: "ada".to_owned(),
                    grants: vec![],
                    users: vec![],
                    mint: vec![],
                    manage: Vec::new(),
                    create: false,
                    by: None,
                    expires: env.now() + Duration::from_hours(1),
                },
            )
            .unwrap();
        let ada = running.bare_client("mono").with_token(&token);
        let phone = TestKey::new(2, "ada@phone");
        let proof = Some((vec![0; 32], "x".to_owned()));
        let (kind, text) = failure(add_key(&ada, "", &phone.line(), proof).await);
        assert_eq!(kind, TransportKind::Rejected, "{text}");
        assert!(off(&text), "{text}");
    });
}

#[test]
fn a_folder_of_an_older_version_with_a_broken_user_file_does_not_start() {
    run(async {
        // Not imported yet: its users' files are read once, at its first start.
        let (_scratch, dir) = folder_with(&Config::default(), &[]).await;
        let users_dir = dir.join(users::USERS_DIR);
        RealEnv::new().fs().create_dir_all(&users_dir).unwrap();
        common::write_file(
            &users_dir.join("ada.toml"),
            b"[grants]\nmono = \"everything\"\n",
        );
        let error = Server::open(RealEnv::new(), &dir, urdd::Options::default())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("ada.toml"), "{error}");
    });
}

#[test]
fn the_tokens_of_sign_ins_last_as_configured() {
    run(async {
        let config = Config {
            login: Login {
                ttl: Duration::from_mins(30),
                ..Login::default()
            },
            ..Config::default()
        };
        let key = TestKey::new(1, "ada@laptop");
        let (_scratch, _dir, running) = served_with(&config, &key, &["*"]).await;
        let signed = sign_in(&running.bare_client("mono"), "ada", &key)
            .await
            .unwrap();
        let left = signed.expires - millis_now();
        assert!((1_795_000..=1_801_000).contains(&left), "{left}");
    });
}
