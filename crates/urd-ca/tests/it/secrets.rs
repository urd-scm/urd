//! No key, secret or token in a `Debug`, nor in an error.

use std::time::Duration;

use urd_ca::{Authority, Files, JoinToken, Links, NodeFile, Revocations, Roles, SecretKey};
use urd_env::RealEnv;

use crate::{Scratch, identity, run};

/// The body of the PEM `pem`: its base64, on one line.
fn body(pem: &str) -> String {
    pem.lines()
        .filter(|line| !line.starts_with("-----"))
        .collect()
}

/// Whether `shown` holds any run of 16 characters of `secret`.
fn leaks(shown: &str, secret: &str) -> bool {
    let secret: Vec<char> = secret.chars().collect();
    secret
        .windows(16)
        .any(|run| shown.contains(&run.iter().collect::<String>()))
}

#[test]
fn a_key_never_shows() {
    let env = RealEnv::new();
    let key = SecretKey::generate(&env).unwrap();
    let pem = key.to_pem();
    let shown = format!("{key:?} {key:#?}");
    assert!(!leaks(&shown, &body(&pem)), "{shown}");
    let authority = Authority::generate(&env).unwrap();
    let shown = format!("{authority:?}");
    assert!(!leaks(&shown, &body(&authority.key_pem())), "{shown}");
    let identity = identity(&env, &authority, 1, "meta".parse().unwrap());
    let key_text = body(&identity.key().to_pem());
    let shown = format!("{identity:?}");
    assert!(!leaks(&shown, &key_text), "{shown}");
    let links = Links::new(
        env.clone(),
        authority.cert(),
        identity,
        Revocations::default(),
    )
    .unwrap();
    let shown = format!("{links:?}");
    assert!(!leaks(&shown, &key_text), "{shown}");
}

#[test]
fn a_token_never_shows() {
    let env = RealEnv::new();
    let authority = Authority::generate(&env).unwrap();
    let token = JoinToken::generate(&env, authority.fingerprint()).unwrap();
    let text = token.expose();
    let shown = format!("{token:?} {token:#?}");
    assert!(!leaks(&shown, &text["urdjoin1_".len()..][16..]), "{shown}");
    assert!(!shown.contains(text.as_str()));
}

#[test]
fn a_refused_token_is_never_in_its_error() {
    let scratch = Scratch::new();
    let env = RealEnv::new();
    let files = Files::new(env.clone(), &scratch.dir);
    let authority = Authority::generate(&env).unwrap();
    let tokens = files.tokens(authority.fingerprint());
    run(async {
        let token = tokens
            .mint("store".parse().unwrap(), Duration::from_hours(1))
            .await
            .unwrap();
        let text = token.expose();
        let secret = &text["urdjoin1_".len()..][16..];
        let refusals = [
            tokens
                .check(&token, "meta".parse().unwrap())
                .await
                .unwrap_err(),
            files
                .tokens(Authority::generate(&env).unwrap().fingerprint())
                .check(&token, Roles::NONE)
                .await
                .unwrap_err(),
        ];
        for refusal in refusals {
            let shown = format!("{refusal} {refusal:?}");
            assert!(!leaks(&shown, secret), "{shown}");
        }
        let granted = tokens.check(&token, Roles::NONE).await.unwrap();
        tokens.consume(granted).await.unwrap();
        let used = tokens.check(&token, Roles::NONE).await.unwrap_err();
        let shown = format!("{used} {used:?}");
        assert!(!leaks(&shown, secret), "{shown}");
    });
}

#[test]
fn a_node_file_that_does_not_read_never_shows_its_key() {
    let scratch = Scratch::new();
    let env = RealEnv::new();
    let files = Files::new(env.clone(), &scratch.dir);
    let authority = Authority::generate(&env).unwrap();
    let identity = identity(&env, &authority, 1, "meta".parse().unwrap());
    let key_text = body(&identity.key().to_pem());
    run(async {
        files
            .write_node(&NodeFile {
                identity,
                authority: String::new(),
                authority_node: None,
            })
            .await
            .unwrap();
    });
    let path = files.dir().join(urd_ca::store::NODE_FILE);
    #[allow(
        clippy::disallowed_methods,
        reason = "the test spoils the file the code wrote"
    )]
    {
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, text.replace("not_after", "not_after_")).unwrap();
    }
    let error = run(files.node()).unwrap_err();
    let shown = format!("{error} {error:?}");
    assert!(!leaks(&shown, &key_text), "{shown}");
}
