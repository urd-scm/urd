//! The calls of the services of signing in, of users and of minted tokens, through a client
//! of the server, as a test makes them: each gives the answer, or the failure as a client
//! reads it.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    dead_code,
    reason = "tests"
)]

use urd_engine::{Error, Transport, TransportKind};
use urd_proto::auth::v1 as pa;
use urd_proto::users::v1 as pu;
use urd_rpc::RemoteClient;

use super::keys::{TestKey, login_message};

/// The kind and the text of the failure of a call that failed on its way.
pub fn failure<T>(result: Result<T, Error>) -> (TransportKind, String) {
    match result {
        Err(Error::Transport(Transport { kind, detail })) => (kind, detail),
        // What a call that worked answers may hold a token: never shown.
        Ok(_) => panic!("the call worked"),
        Err(other) => panic!("not a failure on the way: {other}"),
    }
}

/// `Auth/Challenge`, for `user` and the key of the line `line`.
pub async fn challenge(
    client: &RemoteClient,
    user: &str,
    line: &str,
) -> Result<pa::ChallengeResponse, Error> {
    let request = pa::ChallengeRequest {
        user: user.to_owned(),
        public_key: line.to_owned(),
        ..Default::default()
    };
    client
        .call_server_with(|connection, config, options| async move {
            pa::AuthClient::new(connection, config)
                .challenge_with_options(request, options)
                .await
                .map(connectrpc::client::UnaryResponse::into_owned)
        })
        .await
}

/// `Auth/SignIn`, for `user`, the challenge `challenge` and the armored `signature`.
pub async fn sign_in_with(
    client: &RemoteClient,
    user: &str,
    challenge: &[u8],
    signature: &str,
) -> Result<pa::SignInResponse, Error> {
    let request = pa::SignInRequest {
        user: user.to_owned(),
        challenge: challenge.to_vec(),
        signature: signature.to_owned(),
        ..Default::default()
    };
    client
        .call_server_with(|connection, config, options| async move {
            pa::AuthClient::new(connection, config)
                .sign_in_with_options(request, options)
                .await
                .map(connectrpc::client::UnaryResponse::into_owned)
        })
        .await
}

/// A whole sign-in of `user` with `key`: a challenge, signed as the server asks.
pub async fn sign_in(
    client: &RemoteClient,
    user: &str,
    key: &TestKey,
) -> Result<pa::SignInResponse, Error> {
    let given = challenge(client, user, &key.line()).await?;
    let signature = key.sign(
        "urd-login",
        &login_message(&given.address, user, &given.challenge),
    );
    sign_in_with(client, user, &given.challenge, &signature).await
}

/// `Users/Show` of `name`.
pub async fn show(client: &RemoteClient, name: &str) -> Result<pu::User, Error> {
    let request = pu::ShowRequest {
        name: name.to_owned(),
        ..Default::default()
    };
    let answer = client
        .call_server_with(|connection, config, options| async move {
            pu::UsersClient::new(connection, config)
                .show_with_options(request, options)
                .await
                .map(connectrpc::client::UnaryResponse::into_owned)
        })
        .await?;
    Ok(answer.user.as_option().cloned().unwrap_or_default())
}

/// `Users/List`.
pub async fn list(client: &RemoteClient) -> Result<Vec<String>, Error> {
    let answer = client
        .call_server_with(|connection, config, options| async move {
            pu::UsersClient::new(connection, config)
                .list_with_options(pu::ListRequest::default(), options)
                .await
                .map(connectrpc::client::UnaryResponse::into_owned)
        })
        .await?;
    Ok(answer.names)
}

/// `Users/Add` of `name`.
pub async fn add(client: &RemoteClient, name: &str) -> Result<pu::User, Error> {
    let request = pu::AddRequest {
        name: name.to_owned(),
        ..Default::default()
    };
    let answer = client
        .call_server_with(|connection, config, options| async move {
            pu::UsersClient::new(connection, config)
                .add_with_options(request, options)
                .await
                .map(connectrpc::client::UnaryResponse::into_owned)
        })
        .await?;
    Ok(answer.user.as_option().cloned().unwrap_or_default())
}

/// `Users/AddKey` of the key of the line `line` to `name`, with `proof` if given: a
/// challenge and its signature.
pub async fn add_key(
    client: &RemoteClient,
    name: &str,
    line: &str,
    proof: Option<(Vec<u8>, String)>,
) -> Result<pu::Key, Error> {
    let request = pu::AddKeyRequest {
        name: name.to_owned(),
        public_key: line.to_owned(),
        proof: proof
            .map(|(challenge, signature)| pu::Proof {
                challenge,
                signature,
                ..Default::default()
            })
            .into(),
        ..Default::default()
    };
    let answer = client
        .call_server_with(|connection, config, options| async move {
            pu::UsersClient::new(connection, config)
                .add_key_with_options(request, options)
                .await
                .map(connectrpc::client::UnaryResponse::into_owned)
        })
        .await?;
    Ok(answer.key.as_option().cloned().unwrap_or_default())
}

/// `Users/RemoveKey` of the key of the fingerprint `fingerprint` of `name`.
pub async fn remove_key(client: &RemoteClient, name: &str, fingerprint: &str) -> Result<(), Error> {
    remove_key_with(client, name, fingerprint, None).await
}

/// `Users/RemoveKey` of the key of the fingerprint `fingerprint` of `name`, with `proof` if
/// given: a challenge and its signature.
pub async fn remove_key_with(
    client: &RemoteClient,
    name: &str,
    fingerprint: &str,
    proof: Option<(Vec<u8>, String)>,
) -> Result<(), Error> {
    let request = pu::RemoveKeyRequest {
        name: name.to_owned(),
        fingerprint: fingerprint.to_owned(),
        proof: proof
            .map(|(challenge, signature)| pu::Proof {
                challenge,
                signature,
                ..Default::default()
            })
            .into(),
        ..Default::default()
    };
    client
        .call_server_with(|connection, config, options| async move {
            pu::UsersClient::new(connection, config)
                .remove_key_with_options(request, options)
                .await
                .map(connectrpc::client::UnaryResponse::into_owned)
        })
        .await?;
    Ok(())
}

/// `Users/Grant` of `op` on `repo` to `name`.
pub async fn grant(
    client: &RemoteClient,
    name: &str,
    repo: &str,
    op: &str,
) -> Result<pu::User, Error> {
    let request = pu::GrantRequest {
        name: name.to_owned(),
        repo: repo.to_owned(),
        op: op.to_owned(),
        ..Default::default()
    };
    let answer = client
        .call_server_with(|connection, config, options| async move {
            pu::UsersClient::new(connection, config)
                .grant_with_options(request, options)
                .await
                .map(connectrpc::client::UnaryResponse::into_owned)
        })
        .await?;
    Ok(answer.user.as_option().cloned().unwrap_or_default())
}

/// `Tokens/Mint` of `request`, asked by the token of `client`.
pub async fn mint(
    client: &RemoteClient,
    request: pa::MintRequest,
) -> Result<pa::MintResponse, Error> {
    client
        .call_server_with(|connection, config, options| async move {
            pa::TokensClient::new(connection, config)
                .mint_with_options(request, options)
                .await
                .map(connectrpc::client::UnaryResponse::into_owned)
        })
        .await
}
