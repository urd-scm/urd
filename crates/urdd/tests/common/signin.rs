//! The calls of the services of signing in, of users, of minted tokens and of repositories,
//! through a client of the server, as a test makes them: each gives the answer, or the
//! failure as a client reads it.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    dead_code,
    reason = "tests"
)]

use std::future::Future;

use connectrpc::client::CallOptions;
use urd_engine::{Error, Transport, TransportKind};
use urd_proto::auth::v1 as pa;
use urd_proto::repos::v1 as pr;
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

/// What a call of the service of repositories answered when it was refused: its code, its
/// words, and its details.
#[derive(Debug)]
pub struct Refused {
    pub code: connectrpc::ErrorCode,
    pub message: String,
    pub details: Vec<connectrpc::ErrorDetail>,
}

impl Refused {
    /// Whether it carries the detail `Taken` that `yours` and `id` make.
    pub fn takes(&self, yours: bool, id: &str) -> bool {
        let taken = pr::Taken {
            yours,
            id: id.to_owned(),
            ..Default::default()
        };
        let wanted = connectrpc::ErrorDetail::from_message(urd_proto::TAKEN_DETAIL, &taken);
        self.details
            .iter()
            .any(|detail| detail.type_url == wanted.type_url && detail.value == wanted.value)
    }
}

/// A call of the service of repositories through `client`'s server, with its token: the
/// answer, or what the server refused.
async fn repos_call<T, F, C>(client: &RemoteClient, call: C) -> Result<T, Refused>
where
    C: FnOnce(pr::ReposClient<connectrpc::client::SharedHttp2Connection>, CallOptions) -> F,
    F: Future<Output = Result<T, connectrpc::ConnectError>>,
{
    let answer = client
        .call_server_with(|connection, config, options| async move {
            let client = pr::ReposClient::new(connection, config);
            Ok::<_, connectrpc::ConnectError>(call(client, options).await)
        })
        .await
        .unwrap();
    answer.map_err(|error| Refused {
        code: error.code,
        message: error.message.clone().unwrap_or_default(),
        details: error.details.clone(),
    })
}

/// `Repos/Create` of `name`, public if `public`, with the first grants `grants` of
/// `(user, op)`: its id.
pub async fn create_repo(
    client: &RemoteClient,
    name: &str,
    public: bool,
    grants: &[(&str, &str)],
) -> Result<String, Refused> {
    let request = pr::CreateRequest {
        name: name.to_owned(),
        public,
        grants: grants
            .iter()
            .map(|(user, op)| pr::Grant {
                user: (*user).to_owned(),
                op: (*op).to_owned(),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };
    repos_call(client, |repos, options| async move {
        repos
            .create_with_options(request, options)
            .await
            .map(|answer| answer.into_owned().id)
    })
    .await
}

/// `Repos/List`, of the repositories the token's user made if `made`: every page.
pub async fn list_repos(client: &RemoteClient, made: bool) -> Result<Vec<pr::Repository>, Refused> {
    let mut all = Vec::new();
    let mut after = None;
    loop {
        let request = pr::ListRequest {
            after: after.clone(),
            limit: 2,
            made,
            ..Default::default()
        };
        let page = repos_call(client, |repos, options| async move {
            repos
                .list_with_options(request, options)
                .await
                .map(connectrpc::client::UnaryResponse::into_owned)
        })
        .await?;
        after = page.repositories.last().map(|repo| repo.name.clone());
        all.extend(page.repositories);
        if !page.more {
            return Ok(all);
        }
    }
}

/// `Repos/SetPublic` of `name`.
pub async fn set_public(client: &RemoteClient, name: &str, public: bool) -> Result<(), Refused> {
    let request = pr::SetPublicRequest {
        name: name.to_owned(),
        public,
        ..Default::default()
    };
    repos_call(client, |repos, options| async move {
        repos
            .set_public_with_options(request, options)
            .await
            .map(drop)
    })
    .await
}

/// `Repos/List` of the repositories in the trash that the token manages: every page.
pub async fn list_trashed(client: &RemoteClient) -> Result<Vec<pr::Repository>, Refused> {
    let mut all = Vec::new();
    let mut after = None;
    loop {
        let request = pr::ListRequest {
            after: after.clone(),
            limit: 2,
            trashed: true,
            ..Default::default()
        };
        let page = repos_call(client, |repos, options| async move {
            repos
                .list_with_options(request, options)
                .await
                .map(connectrpc::client::UnaryResponse::into_owned)
        })
        .await?;
        after = page.repositories.last().map(|repo| repo.name.clone());
        all.extend(page.repositories);
        if !page.more {
            return Ok(all);
        }
    }
}

/// `Repos/Rename` of `name` to `new_name`.
pub async fn rename_repo(client: &RemoteClient, name: &str, new_name: &str) -> Result<(), Refused> {
    let request = pr::RenameRequest {
        name: name.to_owned(),
        new_name: new_name.to_owned(),
        ..Default::default()
    };
    repos_call(client, |repos, options| async move {
        repos.rename_with_options(request, options).await.map(drop)
    })
    .await
}

/// `Repos/Delete` of `name`: when the server purges it, in milliseconds.
pub async fn delete_repo(client: &RemoteClient, name: &str) -> Result<i64, Refused> {
    let request = pr::DeleteRequest {
        name: name.to_owned(),
        ..Default::default()
    };
    repos_call(client, |repos, options| async move {
        repos
            .delete_with_options(request, options)
            .await
            .map(|answer| answer.into_owned().purged)
    })
    .await
}

/// `Repos/Restore` of `name`.
pub async fn restore_repo(client: &RemoteClient, name: &str) -> Result<(), Refused> {
    let request = pr::RestoreRequest {
        name: name.to_owned(),
        ..Default::default()
    };
    repos_call(client, |repos, options| async move {
        repos.restore_with_options(request, options).await.map(drop)
    })
    .await
}

/// `Repos/Purge` of `name`, confirmed with `confirm`.
pub async fn purge_repo(client: &RemoteClient, name: &str, confirm: &str) -> Result<(), Refused> {
    let request = pr::PurgeRequest {
        name: name.to_owned(),
        confirm: confirm.to_owned(),
        ..Default::default()
    };
    repos_call(client, |repos, options| async move {
        repos.purge_with_options(request, options).await.map(drop)
    })
    .await
}
