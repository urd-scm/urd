//! Tokens of a server: signed by its root key, narrowed by their holders, checked against
//! each call.
//!
//! A server has a root key pair. Its private half signs tokens ([`RootKey::mint`] for one
//! grant, [`RootKey::mint_rights`] for the rights of a user who signed in, or of one a
//! service acting for people had a token minted for); its public half is all a checker
//! needs ([`Verifier`]): no list of tokens, no call to anyone.
//! A token says who holds it, which repositories it is for, what it allows and until when.
//! Its holder can narrow it, alone and with no key ([`Token::narrow`]): a token that only
//! reads, or only one repository, or for a shorter time, to hand to a program it runs. The
//! server honours a narrowed token with no change, since the narrowing travels inside it.
//!
//! The tokens are [Biscuit](https://www.biscuitsec.org) tokens: blocks of Datalog facts and
//! checks, each block signed, the first by the root key. A block a holder adds can only add
//! checks, which every call must then pass: it can take rights away, never add one.
//!
//! # The facts of a token
//!
//! The first block, signed by the root key, holds these facts. Their names are part of the
//! format: a server, and every program that narrows tokens, reads them by these names.
//!
//! | Fact | What it says |
//! |---|---|
//! | `user($name)` | who the token was made for: the name the logs give, and the name a server checks against the people of each region of a repository |
//! | `repo($name)` | the repository it is for; `repo("*")` for every repository of the server |
//! | `op($op)` | the most it allows, `"read"`, `"write"` or `"admin"`: each allows what those before it allow |
//! | `right($repo, $op)` | in a token of a user's rights: `$op`, the most it allows on the repository `$repo`, or on every one for `"*"` |
//! | `users($repo)` | in a token of a user's rights: it manages the users of the repository `$repo`, or of every one for `"*"`: it makes users, adds and removes their keys, and grants them read or write there |
//! | `mint($repo)` | in a token of a user's rights: the mint right, of a service acting for people such as a forge, which has the server mint tokens for the users of the repository `$repo`, or of every one for `"*"` |
//! | `minted_by($id)` | in a token the server minted at the call of a token of the mint right: the id of that token's first block, in hexadecimal; revoking that token revokes this one |
//! | `agent($model, $id, $program)` | in such a token: the agent the asking service said acts for the user, an empty text for a part it did not give; declared, never proven |
//! | `expires($date)` | when it expires; the block also checks it itself, with `check if time($time), $time <= $date` |
//! | `path($prefix)` | kept for folder access: a token limited to the folders under these prefixes. None is written yet, and a token without one covers every path |
//!
//! A token of one grant has one `repo` and one `op`, and no `path`: the rights it gives are
//! those of its `repo` facts with its `op` facts, so a token with two of either gives every
//! pair. A token of a user's rights has none of either, and a `right` per repository, of
//! which the largest that reaches a repository holds, a `users` per repository whose users
//! it manages, and a `mint` per repository it has tokens minted for. The users right and the
//! mint right are apart from the operations: `admin` holds neither, and neither reads
//! anything.
//!
//! The `user` of a token is a name its server's admin chose when the token was minted, and
//! the same name is what the admin writes in a region of a repository: a folder whose files
//! only its readers read and only its writers write. A server lets a call read or write in a
//! region only if the token's user is of its people, whatever the token's `op`: a token
//! that administers the repository changes the regions, and has no access to a region its
//! user is not in. A name stands for one user: there are no groups.
//!
//! # The facts of a call
//!
//! A server checks a token against each call. It gives the token these facts, which the
//! checks a holder adds may name:
//!
//! | Fact | What it says |
//! |---|---|
//! | `time($date)` | the server's time, from its environment |
//! | `resource($name)` | the repository the call is for; `resource("*")` for a service of the server itself, such as the one that makes repositories |
//! | `operation($op)` | what the call needs: `"read"`, `"write"` or `"admin"`; `"users"` to manage the users of the resource ([`Verifier::check_users`]); `"mint"` to have the server mint tokens for the users of the resource ([`Verifier::check_mint`]); `"account"` to reach the keys of the token's own user, with `resource("*")` ([`Verifier::check_account`]) |
//!
//! And one policy, which the facts of the token's first block alone can meet: the call is
//! allowed if the token names a user and either its `op` allows the call's `operation` and
//! its `repo` is the call's `resource` or `"*"`; or one of its `right` facts does so; or the
//! call manages users and one of its `users` facts names the `resource` or `"*"`; or the call
//! mints and one of its `mint` facts names the `resource` or `"*"`; or the call is on the
//! account of its user. An operation allows those below it, `"admin"` neither `"users"`,
//! `"mint"` nor `"account"`. Then every check of every block must pass.
//! So a holder narrows a token with checks such as `check if operation("read")`, `check if
//! resource("mono")` or `check if time($time), $time <= 2026-12-23T00:00:00Z`. A token
//! narrowed to operations or to a repository no longer reaches its user's account: given to
//! a program, it does not add keys.
//!
//! # Two failures
//!
//! A check fails one of two ways, kept apart ([`Refusal`]), because a client acts on each in
//! its own way:
//!
//! - **unauthenticated**: no token, one that does not read, one not signed by this
//!   server's key, one changed after it was signed, an expired one, a revoked one: the
//!   caller needs another token;
//! - **denied**: a good token that does not allow this call: another token may, or none.
//!
//! A token that would allow the call at an earlier time has expired: it is refused as
//! unauthenticated, whether the first block's expiry or one its holder added ran out.
//!
//! # Revocation
//!
//! Each block of a token has an id, which no other token shares ([`Token::ids`]). A
//! [`Verifier`] is given the ids it must refuse ([`Revoked`]): an id of a first block
//! revokes the token and every token narrowed from it, the id of a later block only the
//! tokens narrowed from that one. The list is short, as tokens are short-lived: an expired
//! token needs no revocation.
//!
//! A token the server minted at the call of a token of the mint right carries the id of
//! that token's first block (`minted_by`): that id listed, the minted token is refused too,
//! from the same call on, as its own would make it. A later block of the asking token
//! listed revokes that narrowed copy, and not the tokens it had minted, which expire within
//! the few minutes they last.
//!
//! # The cost of a check
//!
//! Verifying a token's signatures is the dearest step. A [`Verifier`] keeps the tokens it
//! verified, by their bytes, up to a bound, so that a client's calls after its first cost
//! only the Datalog of each call.
//!
//! # The tokens a user keeps
//!
//! A user keeps a token per server in a file of their own, which the command line writes
//! and reads, and the daemon of their machine reads: [`kept`] reads it.
//!
//! # SSH keys and signatures
//!
//! A server signs a person in with an SSH key they hold: [`ssh`] reads SSH public keys and
//! the signatures `ssh-keygen -Y sign` makes, strictly, and checks them, for the keys of
//! Ed25519 and of ECDSA on P-256 alone, those of hardware security keys among them.
//!
//! Left to others: where a server keeps its key and the revoked ids, where a user's file of
//! tokens is and how it is written, and which operation each call of a service needs.

pub mod kept;
mod key;
mod revoked;
pub mod ssh;
mod token;
mod verify;

pub use key::{KeyError, PublicKey, RootKey};
pub use revoked::{Revoked, RevokedError};
pub use token::{Agent, Grant, MintedBy, Narrowing, Op, Repos, Rights, Token, TokenError};
pub use verify::{CACHED, Call, Caller, Refusal, Target, Verifier};
