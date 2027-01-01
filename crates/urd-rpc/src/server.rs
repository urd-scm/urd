//! The server: any repository's interface, offered over HTTP to Connect, gRPC and gRPC-Web
//! clients, with its readable views beside it ([`crate::view`]).
//!
//! The repository a call is for is the start of the path of its URL: a call of the method
//! `Method` of the repository `mono` posts to `/mono/urd.repo.v1.Repo/Method`, or to
//! `/mono/urd.view.v1.View/Method` for a view (and so for the watch of refs, the regions and
//! the objects). A
//! [`Resolve`] finds each repository by that name; a name it does not know is answered
//! with Connect's `not_found`, without the detail a repository's error carries.
//!
//! A server that takes calls from others checks a token on each, with a
//! [`Guard`](crate::Guard) among the interceptors of its [`ServiceOptions`], before the call's
//! body is read.
//!
//! The server trusts nothing a client sends. Every value is read as the interface's types
//! read it ([`crate::wire`]), and a request that does not read is refused with
//! `invalid_argument` before any repository sees it. What reads is handed to the
//! repository, which checks everything else as it does for a caller in its process.

use std::convert::Infallible;
use std::future::Future;
use std::str::FromStr;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use connectrpc::server::{ConnectionConfig, ConnectionInfo, serve_connection};
use connectrpc::{
    Chain, ConnectError, ConnectRpcService, DeadlinePolicy, Interceptor, Limits, RequestContext,
    Response, ServiceRequest, ServiceResult,
};
use http::Request;
use http::uri::{PathAndQuery, Uri};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use urd_engine::state::{encode_tag, tag_key};
use urd_engine::{Error, RepoApi, WorkspaceName};
use urd_env::Listener;
use urd_proto::attach::v1 as pt;
use urd_proto::attest::v1 as pa;
use urd_proto::objects::v1 as po;
use urd_proto::regions::v1 as pr;
use urd_proto::v1 as pb;
use urd_proto::view::v1 as pv;
use urd_proto::watch::v1 as pw;

use crate::MAX_MESSAGE_BYTES;
use crate::auth::Administers;
use crate::errors::to_connect;
use crate::objects::ObjectStore;
use crate::watch::{RefFeed, WorkspaceFeed};
use crate::wire::{self, Bad, id, id_bytes, ids, ids_bytes, size};

/// What finds the repositories a server serves, by the names their URLs give.
pub trait Resolve: Send + Sync + 'static {
    /// The repositories it finds.
    type Repo: RepoApi + 'static;

    /// The repository named `name`, if there is one. The name is the path of the URL
    /// before the service, without its leading slash: it may hold slashes of its own.
    fn resolve(&self, name: &str) -> Option<Arc<Self::Repo>>;

    /// The store of objects of the repository named `name`, for the service of objects
    /// (`urd.objects.v1.Objects`); by default none, and the service answers
    /// `unimplemented`.
    ///
    /// The repository's own calls, [`resolve`](Self::resolve)'s, check what they store; the
    /// service of objects reads frames from this store as it holds them, and checks what it
    /// stores here as the repository would.
    fn objects(&self, name: &str) -> Option<ObjectStore> {
        let _ = name;
        None
    }

    /// The repository named `name`, for a call whose request carries `extensions`: what
    /// the server's interceptors put there before the call was read, such as who the
    /// caller is. By default [`resolve`](Self::resolve)'s answer, whoever calls.
    ///
    /// A server that answers each caller with a repository of its own overrides it: one
    /// that sends the calls on to another server with the caller's token, or one whose
    /// repository acts for the caller a [`Guard`](crate::Guard) left (the workspaces it makes
    /// are the caller's, and the moves it makes say the caller made them).
    fn resolve_for(&self, name: &str, extensions: &http::Extensions) -> Option<Arc<Self::Repo>> {
        let _ = extensions;
        self.resolve(name)
    }

    /// The feed of the moves of the refs of the repository named `name`, for the watch of
    /// refs (`urd.watch.v1.Watch`); by default none, and the watch answers
    /// `unimplemented`.
    ///
    /// The server tells it each ref it makes or moves through
    /// [`resolve`](Self::resolve)'s repository, before it answers the call that did; so it
    /// must be the only way the repository's refs move while it is served.
    fn ref_feed(&self, name: &str) -> Option<RefFeed> {
        let _ = name;
        None
    }

    /// The feed of the moves of the workspaces of the repository named `name`, for the
    /// watch of workspaces (`urd.watch.v1.Watch/WatchWorkspaces`); by default none, and the
    /// watch answers `unimplemented`.
    ///
    /// [`resolve`](Self::resolve)'s repository must tell it of each move of a workspace once
    /// the move committed, by whatever way it moves, as an engine does with
    /// [`on_workspace_move`](urd_engine::Engine::on_workspace_move): a move it is not told
    /// of reaches a watcher only with a later one, from the log.
    fn workspace_feed(&self, name: &str) -> Option<WorkspaceFeed> {
        let _ = name;
        None
    }
}

impl<A, F> Resolve for F
where
    A: RepoApi + 'static,
    F: Fn(&str) -> Option<Arc<A>> + Send + Sync + 'static,
{
    type Repo = A;

    fn resolve(&self, name: &str) -> Option<Arc<A>> {
        self(name)
    }
}

/// The HTTP service of the repositories `resolver` finds, and of their readable views: an
/// axum router, to which a server adds the layers it needs (logs, limits of its own) with
/// [`axum::Router::layer`], before it serves the router with [`serve`].
///
/// It reads every request whose body is at most [`MAX_MESSAGE_BYTES`], so that the largest
/// call a repository takes, encoded as JSON, reaches it; a repository refuses what is past
/// its own bounds, as it would in the caller's process.
pub fn router<R: Resolve>(resolver: R) -> axum::Router {
    router_with(resolver, &ServiceOptions::default())
}

/// As [`router`], with what a server adds to each call of the service: see
/// [`ServiceOptions`].
pub fn router_with<R: Resolve>(resolver: R, options: &ServiceOptions) -> axum::Router {
    let handlers = Arc::new(Handlers { resolver });
    let services = Chain(
        Chain(
            Chain(
                Chain(
                    pb::RepoServer::from_arc(Arc::clone(&handlers)),
                    pv::ViewServer::from_arc(Arc::clone(&handlers)),
                ),
                pw::WatchServer::from_arc(Arc::clone(&handlers)),
            ),
            pr::RegionsServer::from_arc(Arc::clone(&handlers)),
        ),
        Chain(
            Chain(
                po::ObjectsServer::from_arc(Arc::clone(&handlers)),
                pa::AttestationsServer::from_arc(Arc::clone(&handlers)),
            ),
            pt::AttachmentsServer::from_arc(handlers),
        ),
    );
    routed(services, options)
}

/// As [`router_with`], with the service of objects answered by `objects` in place of the
/// stores [`Resolve::objects`] gives: for a server whose objects are not a store's, as a
/// cache that fetches what it lacks from another server. It finds the repository of each
/// call with [`called_repo`].
pub fn router_with_objects<R, O>(
    resolver: R,
    objects: Arc<O>,
    options: &ServiceOptions,
) -> axum::Router
where
    R: Resolve,
    O: po::Objects,
{
    let handlers = Arc::new(Handlers { resolver });
    let services = Chain(
        Chain(
            Chain(
                Chain(
                    pb::RepoServer::from_arc(Arc::clone(&handlers)),
                    pv::ViewServer::from_arc(Arc::clone(&handlers)),
                ),
                pw::WatchServer::from_arc(Arc::clone(&handlers)),
            ),
            pr::RegionsServer::from_arc(Arc::clone(&handlers)),
        ),
        Chain(
            Chain(
                po::ObjectsServer::from_arc(objects),
                pa::AttestationsServer::from_arc(Arc::clone(&handlers)),
            ),
            pt::AttachmentsServer::from_arc(handlers),
        ),
    );
    routed(services, options)
}

/// The name of the repository a call is for, from the extensions of its request, where the
/// server puts it before any interceptor sees the call; `None` for a call whose path names
/// none.
pub fn called_repo(extensions: &http::Extensions) -> Option<&str> {
    extensions
        .get::<RepoName>()
        .map(|name| name.0.as_str())
        .filter(|name| !name.is_empty())
}

/// The router of `services`, with the server's limits and `options`.
fn routed<D: connectrpc::Dispatcher>(services: D, options: &ServiceOptions) -> axum::Router {
    let limits = Limits::default()
        .with_max_message_size(MAX_MESSAGE_BYTES)
        .with_max_request_body_size(MAX_MESSAGE_BYTES);
    let mut service = ConnectRpcService::new(services).with_limits(limits);
    if let Some(limit) = options.time_limit {
        service = service.with_deadline_policy(
            DeadlinePolicy::new()
                .with_max(limit)
                .with_default_timeout(limit),
        );
    }
    for interceptor in &options.interceptors {
        service = service.with_interceptor_arc(Arc::clone(interceptor));
    }
    axum::Router::new().fallback_service(Named { inner: service })
}

/// What a server adds to each call of the service of its repositories, past what a
/// [`router`] does.
///
/// - **Interceptors**, which see each call in their order: the first before its body is
///   read, from its headers and the extensions of its request, where it can refuse it with
///   the error the client gets, in the call's protocol; then around the call. The name of
///   the repository is out of the path by then: the URL a call came with is that of the
///   service alone.
/// - **A time limit**: a call that takes longer, its request read included, is cut, and
///   fails with `deadline_exceeded`. A client that asks for less time gets less.
#[derive(Clone, Default)]
pub struct ServiceOptions {
    interceptors: Vec<Arc<dyn Interceptor>>,
    time_limit: Option<Duration>,
}

impl ServiceOptions {
    /// The same options, with `interceptor` after the others.
    #[must_use]
    pub fn with_interceptor(mut self, interceptor: Arc<dyn Interceptor>) -> Self {
        self.interceptors.push(interceptor);
        self
    }

    /// The same options, with every call cut at `limit`.
    #[must_use]
    pub fn with_time_limit(mut self, limit: Duration) -> Self {
        self.time_limit = Some(limit);
        self
    }
}

impl std::fmt::Debug for ServiceOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServiceOptions")
            .field("interceptors", &self.interceptors.len())
            .field("time_limit", &self.time_limit)
            .finish()
    }
}

/// Serves `router` on each connection `listener` accepts, until `shutdown` resolves; then
/// lets the calls under way finish, and returns.
///
/// The listener comes from the environment's network, so a server runs the same over the
/// real network and in a simulation. A connection that fails is closed alone; a failure to
/// accept one does not stop the server.
pub async fn serve<L: Listener>(
    listener: L,
    router: axum::Router,
    shutdown: impl Future<Output = ()> + Send,
) {
    // Closed when the server stops: each connection waits on it to wind down, as a
    // semaphore that never gives a permit wakes every waiter once closed.
    let stop = Arc::new(Semaphore::new(0));
    let mut connections = JoinSet::new();
    let config = ConnectionConfig::new();
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            biased;
            () = &mut shutdown => break,
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
            accepted = listener.accept() => match accepted {
                Ok((stream, peer)) => {
                    let stop = Arc::clone(&stop);
                    connections.spawn(serve_connection(
                        stream,
                        ConnectionInfo::new().with_peer_addr(peer),
                        router.clone(),
                        config.clone(),
                        async move {
                            // Never a permit: this returns once the semaphore is closed.
                            drop(stop.acquire().await);
                        },
                    ));
                }
                // A failure that may repeat at once, as when the process has no file
                // left: a pause keeps the loop from spinning.
                Err(_) => tokio::time::sleep(ACCEPT_PAUSE).await,
            },
        }
    }
    stop.close();
    while connections.join_next().await.is_some() {}
}

/// How long the server waits after a failure to accept a connection.
const ACCEPT_PAUSE: Duration = Duration::from_millis(50);

/// The name of the repository a call is for, as the path of its URL gives it.
#[derive(Clone, Debug)]
pub(crate) struct RepoName(pub(crate) String);

/// The header of a call made in a workspace: the workspace's name. A client in a workspace
/// sends it with each call ([`RemoteClient::in_workspace`](crate::RemoteClient::in_workspace)),
/// so that what the call writes goes to the workspace's bubble, and what it reads is looked
/// for there first.
pub const WORKSPACE_HEADER: &str = "urd-workspace";

/// The workspace a call is made in, as its header [`WORKSPACE_HEADER`] names it: what the
/// server leaves in the extensions of the call, for a resolver to hand the repository it
/// gives the call ([`Resolve::resolve_for`]), as an engine's
/// [`in_workspace`](urd_engine::Engine::in_workspace). A header that names no workspace is
/// left out, and the call is made in none.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InWorkspace(pub WorkspaceName);

/// The repository a server found for the name a call gives, which it leaves in the call's
/// extensions before the interceptors: for a server whose repositories have permanent ids,
/// and may be renamed, or called by a name they had.
///
/// The [`Guard`](crate::Guard) checks the token against the name the call gave and the id
/// ([`Target::Known`](urd_auth::Target::Known)), and asks whether the repository is public
/// of `id:` and the id; every handler of the call reaches the repository by `key`, through
/// the server's [`Resolve`], so that the whole call reaches the one repository found, even
/// if its name changes meanwhile. Its answers still name the repository as the call did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    /// What the server's [`Resolve`] finds the repository by.
    pub key: String,
    /// Its permanent id, in hexadecimal.
    pub id: String,
}

/// Takes the name of the repository out of the path of each request, into the request's
/// extensions, and hands the request on with the path the service knows.
#[derive(Clone)]
struct Named<S> {
    inner: S,
}

impl<S, B> tower::Service<Request<B>> for Named<S>
where
    S: tower::Service<Request<B>, Error = Infallible>,
{
    type Response = S::Response;
    type Error = Infallible;
    type Future = S::Future;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut request: Request<B>) -> Self::Future {
        if let Some((name, rest)) = split_path(request.uri()) {
            let mut parts = request.uri().clone().into_parts();
            parts.path_and_query = Some(rest);
            if let Ok(uri) = Uri::from_parts(parts) {
                *request.uri_mut() = uri;
                request.extensions_mut().insert(RepoName(name));
            }
        }
        let named = request
            .headers()
            .get(WORKSPACE_HEADER)
            .and_then(|value| value.to_str().ok())
            .and_then(|name| WorkspaceName::new(name).ok());
        if let Some(name) = named {
            request.extensions_mut().insert(InWorkspace(name));
        }
        self.inner.call(request)
    }
}

/// The name of the repository in the path of `uri`, and the path and query without it;
/// none for a path that names neither service.
fn split_path(uri: &Uri) -> Option<(String, PathAndQuery)> {
    let path = uri.path();
    // The first service the path names ends the repository's name.
    let at = [
        urd_proto::SERVICE,
        urd_proto::VIEW_SERVICE,
        urd_proto::OBJECTS_SERVICE,
        urd_proto::WATCH_SERVICE,
        urd_proto::REGIONS_SERVICE,
        urd_proto::ATTEST_SERVICE,
        urd_proto::ATTACH_SERVICE,
    ]
    .iter()
    .filter_map(|service| path.find(&format!("/{service}/")))
    .min()?;
    let name = path.get(1..at).unwrap_or_default().to_owned();
    let rest = match uri.query() {
        Some(query) => format!("{}?{query}", &path[at..]),
        None => path[at..].to_owned(),
    };
    Some((name, PathAndQuery::from_str(&rest).ok()?))
}

/// The handlers of the two services: each reads its request, asks the repository, and
/// writes its answer.
pub(crate) struct Handlers<R> {
    resolver: R,
}

impl<R: Resolve> Handlers<R> {
    /// The repository a call is for.
    pub(crate) fn repo(&self, ctx: &RequestContext) -> Result<Arc<R::Repo>, ConnectError> {
        let name = Self::name(ctx)?;
        self.resolver
            .resolve_for(Self::key(ctx, name), ctx.extensions())
            .ok_or_else(|| ConnectError::not_found(format!("no repository named {name:?}")))
    }

    /// The feed of the moves of the refs of the repository a call is for.
    pub(crate) fn ref_feed(&self, ctx: &RequestContext) -> Result<RefFeed, ConnectError> {
        self.repo(ctx)?;
        let name = Self::name(ctx)?;
        self.resolver.ref_feed(Self::key(ctx, name)).ok_or_else(|| {
            ConnectError::unimplemented(format!(
                "the refs of the repository {name:?} are not watched here"
            ))
        })
    }

    /// The feed of the moves of the workspaces of the repository a call is for.
    pub(crate) fn workspace_feed(
        &self,
        ctx: &RequestContext,
    ) -> Result<WorkspaceFeed, ConnectError> {
        self.repo(ctx)?;
        let name = Self::name(ctx)?;
        self.resolver
            .workspace_feed(Self::key(ctx, name))
            .ok_or_else(|| {
                ConnectError::unimplemented(format!(
                    "the workspaces of the repository {name:?} are not watched here"
                ))
            })
    }

    /// Tells the feed of the repository a call is for, if it has one, that the ref `name`
    /// is now `now`, as the call that made or moved it answers.
    fn moved(&self, ctx: &RequestContext, name: &str, now: Option<&pb::Ref>) {
        let Ok(repo) = Self::name(ctx) else {
            return;
        };
        let Some(feed) = self.resolver.ref_feed(Self::key(ctx, repo)) else {
            return;
        };
        // What the repository answered reads: it is written from its own values.
        if let (Ok(name), Some(Ok(now))) = (wire::ref_name(name, "name"), now.map(wire::reference))
        {
            feed.moved(&name, &now);
        }
    }

    /// Tells the feed of the repository's refs of the move of a land, `request` answered
    /// `answer`: once per transaction, by the land whose changesets end it, as the others of
    /// a batch answer with the same ref.
    fn landed(&self, ctx: &RequestContext, request: &pb::LandRequest, answer: &pb::LandResponse) {
        let last = answer.landed.last().map(|pair| pair.landed.as_slice());
        let after = answer.after.as_option();
        if last.is_some() && last == after.map(|after| after.head.as_slice()) {
            self.moved(ctx, &request.onto, after);
        }
    }

    /// Tells the feed of the repository's refs of the land onto `land` that a call which
    /// made a changeset asked for, if it landed, as [`landed`](Self::landed) tells it of a
    /// land.
    #[allow(
        clippy::ref_option,
        reason = "the field of the request, as the handlers keep it"
    )]
    fn made_landed(&self, ctx: &RequestContext, land: &Option<String>, answer: &impl MayLand) {
        if let (Some(onto), Some(answer)) = (land, answer.landed()) {
            let request = pb::LandRequest {
                onto: onto.clone(),
                ..Default::default()
            };
            self.landed(ctx, &request, answer);
        }
    }

    /// The repository a call that makes or moves a workspace is for, acting for the caller
    /// the guard left, and who that caller is.
    fn repo_for(&self, ctx: &RequestContext) -> Result<(Arc<R::Repo>, Who), ConnectError> {
        let repo = self.repo(ctx)?;
        let user = ctx
            .extensions()
            .get::<urd_auth::Caller>()
            .map(|caller| caller.user.clone());
        let admin = ctx
            .extensions()
            .get::<Administers>()
            .is_some_and(|administers| administers.0);
        Ok((repo, Who { user, admin }))
    }

    /// The store of objects of the repository a call is for.
    pub(crate) fn objects(&self, ctx: &RequestContext) -> Result<ObjectStore, ConnectError> {
        self.repo(ctx)?;
        let name = Self::name(ctx)?;
        self.resolver.objects(Self::key(ctx, name)).ok_or_else(|| {
            ConnectError::unimplemented(format!(
                "the objects of the repository {name:?} are not served here"
            ))
        })
    }

    /// What the resolver finds the repository of a call by, whose name is `name`: the key
    /// of the repository the server found ([`Found`]), or the name.
    fn key<'a>(ctx: &'a RequestContext, name: &'a str) -> &'a str {
        ctx.extensions()
            .get::<Found>()
            .map_or(name, |found| found.key.as_str())
    }

    /// The name of the repository a call is for.
    fn name(ctx: &RequestContext) -> Result<&str, ConnectError> {
        let name = ctx
            .extensions()
            .get::<RepoName>()
            .map_or("", |name| name.0.as_str());
        if name.is_empty() {
            return Err(ConnectError::not_found("the URL names no repository"));
        }
        Ok(name)
    }
}

/// Who a call is from, as the guard left it.
pub(crate) struct Who {
    /// The user its token names; `None` on a server that checks no token, where every
    /// caller writes every workspace.
    user: Option<String>,
    /// Whether its token administers the repository, which writes every workspace.
    admin: bool,
}

/// The trait of the service, one method per call, each handed to the function of the same
/// name in [`calls`]: with the repository alone, or for the calls that make or move a
/// workspace, with the repository acting for the caller and who the caller is. A call marked
/// `[moved]` makes or moves the ref its request names, or sets its rules, and its answer
/// holds the ref as it is now: the feed of the repository's refs is told before the call is answered, so that a
/// watcher hears of the move about when its caller does. An acting call marked with a method
/// of [`Handlers`] hands it the request and the answer, to tell the feed so; marked with a
/// method and a field of the request, `[method: field]`, it hands the field alone, so that
/// a request of many bytes is not copied for it.
macro_rules! handlers {
    (
        $($method:ident: $request:ident => $response:ident $([$moved:ident])?,)*
        ;
        $($acting:ident: $acting_request:ident => $acting_response:ident
            $([$notify:ident $(: $kept:ident)?])?,)*
    ) => {
        #[allow(refining_impl_trait, reason = "each answer is of the call's own message")]
        impl<R: Resolve> pb::Repo for Handlers<R> {
            $(
                fn $method(
                    &self,
                    ctx: RequestContext,
                    request: ServiceRequest<'_, pb::$request>,
                ) -> impl Future<Output = ServiceResult<pb::$response>> + Send {
                    let request = request.to_owned_message();
                    async move {
                        let repo = self.repo(&ctx)?;
                        $( let $moved = request.name.clone(); )?
                        let answer = calls::$method(&*repo, request).await?;
                        $( self.moved(&ctx, &$moved, answer.r#ref.as_option()); )?
                        Response::ok(answer)
                    }
                }
            )*
            $(
                fn $acting(
                    &self,
                    ctx: RequestContext,
                    request: ServiceRequest<'_, pb::$acting_request>,
                ) -> impl Future<Output = ServiceResult<pb::$acting_response>> + Send {
                    let request = request.to_owned_message();
                    async move {
                        let (repo, who) = self.repo_for(&ctx)?;
                        $( let $notify = request$(.$kept)?.clone(); )?
                        let answer = calls::$acting(&*repo, &who, request).await?;
                        $( self.$notify(&ctx, &$notify, &answer); )?
                        Response::ok(answer)
                    }
                }
            )*
        }
    };
}

handlers! {
    has_contents: HasContentsRequest => HasContentsResponse,
    put_contents: PutContentsRequest => PutContentsResponse,
    put_change_lists: PutChangeListsRequest => PutChangeListsResponse,
    read_content: ReadContentRequest => ReadContentResponse,
    content_infos: ContentInfosRequest => ContentInfosResponse,
    contents_of_git_blobs: ContentsOfGitBlobsRequest => ContentsOfGitBlobsResponse,
    workspace: WorkspaceRequest => WorkspaceResponse,
    put_changesets: PutChangesetsRequest => PutChangesetsResponse,
    workspace_info: WorkspaceInfoRequest => WorkspaceInfoResponse,
    workspaces: WorkspacesRequest => WorkspacesResponse,
    workspace_log: WorkspaceLogRequest => WorkspaceLogResponse,
    reference: ReferenceRequest => ReferenceResponse,
    refs: RefsRequest => RefsResponse,
    make_ref: MakeRefRequest => MakeRefResponse [moved],
    move_ref: MoveRefRequest => MoveRefResponse [moved],
    set_ref_rules: SetRefRulesRequest => SetRefRulesResponse [moved],
    tag: TagRequest => TagResponse,
    tags: TagsRequest => TagsResponse,
    tag_changesets: TagChangesetsRequest => TagChangesetsResponse,
    make_tag: MakeTagRequest => MakeTagResponse,
    declare_source: DeclareSourceRequest => DeclareSourceResponse,
    declaration: DeclarationRequest => DeclarationResponse,
    map_ids: MapIdsRequest => MapIdsResponse,
    mapped_ids: MappedIdsRequest => MappedIdsResponse,
    find_mapped_ids: FindMappedIdsRequest => FindMappedIdsResponse,
    changesets: ChangesetsRequest => ChangesetsResponse,
    entry: EntryRequest => EntryResponse,
    list_dir: ListDirRequest => ListDirResponse,
    root_tree: RootTreeRequest => RootTreeResponse,
    git_tree: GitTreeRequest => GitTreeResponse,
    list_tree: ListTreeRequest => ListTreeResponse,
    find_changesets: FindChangesetsRequest => FindChangesetsResponse,
    history: HistoryRequest => HistoryResponse,
    is_ancestor: IsAncestorRequest => IsAncestorResponse,
    merge_bases: MergeBasesRequest => MergeBasesResponse,
    first_parent_ancestor: FirstParentAncestorRequest => FirstParentAncestorResponse,
    file_changes: FileChangesRequest => FileChangesResponse,
    changed_files: ChangedFilesRequest => ChangedFilesResponse,
    change_versions: ChangeVersionsRequest => ChangeVersionsResponse,
    read_conflict: ReadConflictRequest => ReadConflictResponse,
    conflicts: ConflictsRequest => ConflictsResponse,
    ;
    caller: CallerRequest => CallerResponse,
    make_workspace: MakeWorkspaceRequest => MakeWorkspaceResponse,
    create_changesets: CreateChangesetsRequest => CreateChangesetsResponse,
    restore_workspace: RestoreWorkspaceRequest => RestoreWorkspaceResponse,
    delete_workspace: DeleteWorkspaceRequest => DeleteWorkspaceResponse,
    set_workspace_onto: SetWorkspaceOntoRequest => SetWorkspaceOntoResponse,
    undelete_workspace: UndeleteWorkspaceRequest => UndeleteWorkspaceResponse,
    set_workspace_expiry: SetWorkspaceExpiryRequest => SetWorkspaceExpiryResponse,
    land: LandRequest => LandResponse [landed],
    commit_files: CommitFilesRequest => CommitFilesResponse [made_landed: land],
    revert: RevertRequest => RevertResponse [made_landed: land],
    graft: GraftRequest => GraftResponse [made_landed: land],
    amend: AmendRequest => AmendResponse,
    sync: SyncRequest => SyncResponse,
}

/// The answer of a call that makes a changeset and may land it.
trait MayLand {
    /// What its land did, if it landed.
    fn landed(&self) -> Option<&pb::LandResponse>;
}

impl MayLand for pb::CommitFilesResponse {
    fn landed(&self) -> Option<&pb::LandResponse> {
        self.landed.as_option()
    }
}

impl MayLand for pb::RevertResponse {
    fn landed(&self) -> Option<&pb::LandResponse> {
        self.landed.as_option()
    }
}

impl MayLand for pb::GraftResponse {
    fn landed(&self) -> Option<&pb::LandResponse> {
        self.landed.as_option()
    }
}

impl From<Bad> for ConnectError {
    fn from(bad: Bad) -> Self {
        ConnectError::invalid_argument(bad.to_string())
    }
}

/// What a server answers for a call the repository failed.
#[allow(
    clippy::needless_pass_by_value,
    reason = "it maps the error of each call"
)]
fn failed(error: Error) -> ConnectError {
    to_connect(&error)
}

/// Each call: its request read, the repository asked, its answer written.
mod calls {
    use super::{
        Bad, ConnectError, Error, RepoApi, Who, encode_tag, failed, id, id_bytes, ids, ids_bytes,
        pb, size, tag_key, wire,
    };
    use urd_engine::{Refusal, WorkspaceName};

    /// What a call gives.
    type Answer<T> = Result<T, ConnectError>;

    pub(super) async fn has_contents<A: RepoApi>(
        repo: &A,
        request: pb::HasContentsRequest,
    ) -> Answer<pb::HasContentsResponse> {
        let ns = wire::namespace(request.region.as_deref())?;
        let ids = ids(&request.ids, "ids")?;
        let held = repo.has_contents_in(&ns, &ids).await.map_err(failed)?;
        Ok(pb::HasContentsResponse {
            held,
            ..Default::default()
        })
    }

    pub(super) async fn put_contents<A: RepoApi>(
        repo: &A,
        request: pb::PutContentsRequest,
    ) -> Answer<pb::PutContentsResponse> {
        let ns = wire::namespace(request.region.as_deref())?;
        let ids = repo
            .put_contents_in(&ns, request.contents)
            .await
            .map_err(failed)?;
        Ok(pb::PutContentsResponse {
            ids: ids_bytes(&ids),
            ..Default::default()
        })
    }

    pub(super) async fn put_change_lists<A: RepoApi>(
        repo: &A,
        request: pb::PutChangeListsRequest,
    ) -> Answer<pb::PutChangeListsResponse> {
        let ids = repo.put_change_lists(request.nodes).await.map_err(failed)?;
        Ok(pb::PutChangeListsResponse {
            ids: ids_bytes(&ids),
            ..Default::default()
        })
    }

    pub(super) async fn read_content<A: RepoApi>(
        repo: &A,
        request: pb::ReadContentRequest,
    ) -> Answer<pb::ReadContentResponse> {
        let ns = wire::namespace(request.region.as_deref())?;
        let content = repo
            .read_content_in(&ns, id(&request.id, "id")?)
            .await
            .map_err(failed)?;
        Ok(pb::ReadContentResponse {
            content,
            ..Default::default()
        })
    }

    pub(super) async fn content_infos<A: RepoApi>(
        repo: &A,
        request: pb::ContentInfosRequest,
    ) -> Answer<pb::ContentInfosResponse> {
        let ns = wire::namespace(request.region.as_deref())?;
        let ids = ids(&request.ids, "ids")?;
        let infos = repo.content_infos_in(&ns, &ids).await.map_err(failed)?;
        Ok(pb::ContentInfosResponse {
            infos: infos
                .iter()
                .map(|info| pb::MaybeContentInfo {
                    info: info
                        .as_ref()
                        .map_or_else(buffa::MessageField::none, |info| {
                            buffa::MessageField::some(wire::content_info_message(info))
                        }),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        })
    }

    pub(super) async fn contents_of_git_blobs<A: RepoApi>(
        repo: &A,
        request: pb::ContentsOfGitBlobsRequest,
    ) -> Answer<pb::ContentsOfGitBlobsResponse> {
        let blobs = request
            .blobs
            .iter()
            .map(|blob| wire::oid(blob, "blobs"))
            .collect::<Result<Vec<_>, Bad>>()?;
        let ns = wire::namespace(request.region.as_deref())?;
        let contents = repo
            .contents_of_git_blobs_in(&ns, &blobs)
            .await
            .map_err(failed)?;
        Ok(pb::ContentsOfGitBlobsResponse {
            contents: contents.into_iter().map(wire::maybe_id_message).collect(),
            ..Default::default()
        })
    }

    pub(super) async fn workspace<A: RepoApi>(
        repo: &A,
        request: pb::WorkspaceRequest,
    ) -> Answer<pb::WorkspaceResponse> {
        let workspace = repo
            .workspace(&wire::workspace_name(&request.name)?)
            .await
            .map_err(failed)?;
        Ok(pb::WorkspaceResponse {
            workspace: workspace
                .as_ref()
                .map_or_else(buffa::MessageField::none, |workspace| {
                    buffa::MessageField::some(wire::workspace_message(workspace))
                }),
            ..Default::default()
        })
    }

    /// Refuses a write of the workspace `name` by `who`, unless `who` owns it or
    /// administers the repository, or the workspace has no owner (the one a repository
    /// starts with, or one made before owners were kept: any token that writes writes it),
    /// or it is not there, or no token was checked.
    async fn owned<A: RepoApi>(repo: &A, who: &Who, name: &WorkspaceName) -> Answer<()> {
        let Some(user) = &who.user else {
            return Ok(());
        };
        if who.admin {
            return Ok(());
        }
        let Some(info) = repo.workspace_info(name).await.map_err(failed)? else {
            return Ok(());
        };
        match info.owner {
            Some(theirs) if theirs != *user => Err(failed(Error::Refused(Refusal::NotOwner {
                name: name.clone(),
                owner: Some(theirs),
            }))),
            _ => Ok(()),
        }
    }

    pub(super) async fn caller<A: RepoApi>(
        repo: &A,
        who: &Who,
        _request: pb::CallerRequest,
    ) -> Answer<pb::CallerResponse> {
        let user = match &who.user {
            // No one: a read of a public repository by a caller its token does not name.
            Some(user) if user.is_empty() => None,
            Some(user) => Some(user.clone()),
            None => repo.caller().await.map_err(failed)?,
        };
        Ok(pb::CallerResponse {
            user,
            ..Default::default()
        })
    }

    pub(super) async fn make_workspace<A: RepoApi>(
        repo: &A,
        _who: &Who,
        request: pb::MakeWorkspaceRequest,
    ) -> Answer<pb::MakeWorkspaceResponse> {
        let name = wire::workspace_name(&request.name)?;
        let base = wire::maybe_id(request.base.as_deref(), "base")?;
        let onto = wire::maybe_ref_name(request.onto.as_deref(), "onto")?;
        let info = repo
            .make_workspace(&name, base, onto.as_ref())
            .await
            .map_err(failed)?;
        Ok(pb::MakeWorkspaceResponse {
            workspace: buffa::MessageField::some(wire::workspace_info_message(&info)),
            ..Default::default()
        })
    }

    pub(super) async fn workspace_info<A: RepoApi>(
        repo: &A,
        request: pb::WorkspaceInfoRequest,
    ) -> Answer<pb::WorkspaceInfoResponse> {
        let info = repo
            .workspace_info(&wire::workspace_name(&request.name)?)
            .await
            .map_err(failed)?;
        Ok(pb::WorkspaceInfoResponse {
            workspace: info
                .as_ref()
                .map_or_else(buffa::MessageField::none, |info| {
                    buffa::MessageField::some(wire::workspace_info_message(info))
                }),
            ..Default::default()
        })
    }

    pub(super) async fn workspaces<A: RepoApi>(
        repo: &A,
        request: pb::WorkspacesRequest,
    ) -> Answer<pb::WorkspacesResponse> {
        let after = request
            .after
            .as_deref()
            .map(wire::workspace_name)
            .transpose()?;
        let page = repo
            .workspaces(
                request.owner.as_deref(),
                after.as_ref(),
                size(request.limit),
            )
            .await
            .map_err(failed)?;
        Ok(wire::workspaces_message(&page))
    }

    pub(super) async fn workspace_log<A: RepoApi>(
        repo: &A,
        request: pb::WorkspaceLogRequest,
    ) -> Answer<pb::WorkspaceLogResponse> {
        let name = wire::workspace_name(&request.name)?;
        let page = repo
            .workspace_log(&name, request.before, size(request.limit))
            .await
            .map_err(failed)?;
        Ok(wire::log_message(&page))
    }

    pub(super) async fn restore_workspace<A: RepoApi>(
        repo: &A,
        who: &Who,
        request: pb::RestoreWorkspaceRequest,
    ) -> Answer<pb::RestoreWorkspaceResponse> {
        let name = wire::workspace_name(&request.name)?;
        owned(repo, who, &name).await?;
        let info = repo
            .restore_workspace(&name, request.version, request.expected)
            .await
            .map_err(failed)?;
        Ok(pb::RestoreWorkspaceResponse {
            workspace: buffa::MessageField::some(wire::workspace_info_message(&info)),
            ..Default::default()
        })
    }

    pub(super) async fn delete_workspace<A: RepoApi>(
        repo: &A,
        who: &Who,
        request: pb::DeleteWorkspaceRequest,
    ) -> Answer<pb::DeleteWorkspaceResponse> {
        let name = wire::workspace_name(&request.name)?;
        owned(repo, who, &name).await?;
        repo.delete_workspace(&name, request.expected)
            .await
            .map_err(failed)?;
        Ok(pb::DeleteWorkspaceResponse::default())
    }

    pub(super) async fn set_workspace_onto<A: RepoApi>(
        repo: &A,
        who: &Who,
        request: pb::SetWorkspaceOntoRequest,
    ) -> Answer<pb::SetWorkspaceOntoResponse> {
        let name = wire::workspace_name(&request.name)?;
        let onto = wire::maybe_ref_name(request.onto.as_deref(), "onto")?;
        owned(repo, who, &name).await?;
        let info = repo
            .set_workspace_onto(&name, onto.as_ref(), request.expected)
            .await
            .map_err(failed)?;
        Ok(pb::SetWorkspaceOntoResponse {
            workspace: buffa::MessageField::some(wire::workspace_info_message(&info)),
            ..Default::default()
        })
    }

    pub(super) async fn undelete_workspace<A: RepoApi>(
        repo: &A,
        _who: &Who,
        request: pb::UndeleteWorkspaceRequest,
    ) -> Answer<pb::UndeleteWorkspaceResponse> {
        let name = wire::workspace_name(&request.name)?;
        let info = repo.undelete_workspace(&name).await.map_err(failed)?;
        Ok(pb::UndeleteWorkspaceResponse {
            workspace: buffa::MessageField::some(wire::workspace_info_message(&info)),
            ..Default::default()
        })
    }

    pub(super) async fn set_workspace_expiry<A: RepoApi>(
        repo: &A,
        who: &Who,
        request: pb::SetWorkspaceExpiryRequest,
    ) -> Answer<pb::SetWorkspaceExpiryResponse> {
        let name = wire::workspace_name(&request.name)?;
        owned(repo, who, &name).await?;
        let info = repo
            .set_workspace_expiry(&name, request.expires, request.expected)
            .await
            .map_err(failed)?;
        Ok(pb::SetWorkspaceExpiryResponse {
            workspace: buffa::MessageField::some(wire::workspace_info_message(&info)),
            ..Default::default()
        })
    }

    pub(super) async fn create_changesets<A: RepoApi>(
        repo: &A,
        who: &Who,
        request: pb::CreateChangesetsRequest,
    ) -> Answer<pb::CreateChangesetsResponse> {
        let workspace = wire::workspace_name(&request.workspace)?;
        owned(repo, who, &workspace).await?;
        let created = repo
            .create_changesets(&workspace, request.changesets, request.expected)
            .await
            .map_err(failed)?;
        Ok(pb::CreateChangesetsResponse {
            head: id_bytes(created.head),
            version: created.version,
            ..Default::default()
        })
    }

    pub(super) async fn commit_files<A: RepoApi>(
        repo: &A,
        who: &Who,
        request: pb::CommitFilesRequest,
    ) -> Answer<pb::CommitFilesResponse> {
        let call = wire::commit_files(request)?;
        owned(repo, who, &call.workspace).await?;
        let created = repo.commit_files(call).await.map_err(failed)?;
        Ok(pb::CommitFilesResponse {
            head: id_bytes(created.head),
            version: created.version,
            landed: wire::maybe_landed_message(created.landed.as_ref()),
            ..Default::default()
        })
    }

    pub(super) async fn revert<A: RepoApi>(
        repo: &A,
        who: &Who,
        request: pb::RevertRequest,
    ) -> Answer<pb::RevertResponse> {
        let call = wire::revert(&request)?;
        owned(repo, who, &call.workspace).await?;
        let applied = repo.revert(call).await.map_err(failed)?;
        Ok(pb::RevertResponse {
            head: id_bytes(applied.head),
            version: applied.version,
            merged: wire::merged_message(&applied.merged),
            landed: wire::maybe_landed_message(applied.landed.as_ref()),
            ..Default::default()
        })
    }

    pub(super) async fn graft<A: RepoApi>(
        repo: &A,
        who: &Who,
        request: pb::GraftRequest,
    ) -> Answer<pb::GraftResponse> {
        let call = wire::graft(&request)?;
        owned(repo, who, &call.workspace).await?;
        let applied = repo.graft(call).await.map_err(failed)?;
        Ok(pb::GraftResponse {
            head: id_bytes(applied.head),
            version: applied.version,
            merged: wire::merged_message(&applied.merged),
            landed: wire::maybe_landed_message(applied.landed.as_ref()),
            ..Default::default()
        })
    }

    pub(super) async fn amend<A: RepoApi>(
        repo: &A,
        who: &Who,
        request: pb::AmendRequest,
    ) -> Answer<pb::AmendResponse> {
        let call = crate::amending::request(request)?;
        owned(repo, who, &call.workspace).await?;
        let amended = repo.amend(call).await.map_err(failed)?;
        Ok(crate::amending::amended_message(&amended))
    }

    pub(super) async fn sync<A: RepoApi>(
        repo: &A,
        who: &Who,
        request: pb::SyncRequest,
    ) -> Answer<pb::SyncResponse> {
        let call = crate::syncing::request(&request)?;
        owned(repo, who, &call.workspace).await?;
        let synced = repo.sync(call).await.map_err(failed)?;
        Ok(crate::syncing::synced_message(&synced))
    }

    pub(super) async fn change_versions<A: RepoApi>(
        repo: &A,
        request: pb::ChangeVersionsRequest,
    ) -> Answer<pb::ChangeVersionsResponse> {
        let change = crate::amending::change_id(&request.change, "change")?;
        let page = repo
            .change_versions(change, request.after, size(request.limit))
            .await
            .map_err(failed)?;
        Ok(crate::amending::versions_message(&page))
    }

    pub(super) async fn put_changesets<A: RepoApi>(
        repo: &A,
        request: pb::PutChangesetsRequest,
    ) -> Answer<pb::PutChangesetsResponse> {
        let ids = repo
            .put_changesets(request.changesets)
            .await
            .map_err(failed)?;
        Ok(pb::PutChangesetsResponse {
            ids: ids_bytes(&ids),
            ..Default::default()
        })
    }

    pub(super) async fn reference<A: RepoApi>(
        repo: &A,
        request: pb::ReferenceRequest,
    ) -> Answer<pb::ReferenceResponse> {
        let reference = repo
            .reference(&wire::ref_name(&request.name, "name")?)
            .await
            .map_err(failed)?;
        Ok(pb::ReferenceResponse {
            r#ref: reference
                .as_ref()
                .map_or_else(buffa::MessageField::none, |reference| {
                    buffa::MessageField::some(wire::ref_message(reference))
                }),
            ..Default::default()
        })
    }

    pub(super) async fn refs<A: RepoApi>(
        repo: &A,
        request: pb::RefsRequest,
    ) -> Answer<pb::RefsResponse> {
        let after = wire::maybe_ref_name(request.after.as_deref(), "after")?;
        let page = repo
            .refs(after.as_ref(), size(request.limit))
            .await
            .map_err(failed)?;
        Ok(wire::refs_message(&page))
    }

    pub(super) async fn make_ref<A: RepoApi>(
        repo: &A,
        request: pb::MakeRefRequest,
    ) -> Answer<pb::MakeRefResponse> {
        let name = wire::ref_name(&request.name, "name")?;
        let rules = wire::rules(request.rules.as_option())?;
        let made = repo
            .make_ref(&name, id(&request.head, "head")?, rules)
            .await
            .map_err(failed)?;
        Ok(pb::MakeRefResponse {
            r#ref: buffa::MessageField::some(wire::ref_message(&made)),
            ..Default::default()
        })
    }

    pub(super) async fn land<A: RepoApi>(
        repo: &A,
        who: &Who,
        request: pb::LandRequest,
    ) -> Answer<pb::LandResponse> {
        let request = crate::landing::request(&request)?;
        owned(repo, who, &request.workspace).await?;
        let landed = repo.land(request).await.map_err(failed)?;
        Ok(crate::landing::landed_message(&landed))
    }

    pub(super) async fn move_ref<A: RepoApi>(
        repo: &A,
        request: pb::MoveRefRequest,
    ) -> Answer<pb::MoveRefResponse> {
        let name = wire::ref_name(&request.name, "name")?;
        let moved = repo
            .move_ref(&name, id(&request.to, "to")?, request.expected)
            .await
            .map_err(failed)?;
        Ok(pb::MoveRefResponse {
            r#ref: buffa::MessageField::some(wire::ref_message(&moved)),
            ..Default::default()
        })
    }

    pub(super) async fn set_ref_rules<A: RepoApi>(
        repo: &A,
        request: pb::SetRefRulesRequest,
    ) -> Answer<pb::SetRefRulesResponse> {
        let name = wire::ref_name(&request.name, "name")?;
        let rules = wire::rules(request.rules.as_option())?;
        let set = repo
            .set_ref_rules(&name, rules, request.expected)
            .await
            .map_err(failed)?;
        Ok(pb::SetRefRulesResponse {
            r#ref: buffa::MessageField::some(wire::ref_message(&set)),
            ..Default::default()
        })
    }

    pub(super) async fn tag<A: RepoApi>(
        repo: &A,
        request: pb::TagRequest,
    ) -> Answer<pb::TagResponse> {
        let tag = repo
            .tag(&wire::ref_name(&request.name, "name")?)
            .await
            .map_err(failed)?;
        Ok(pb::TagResponse {
            tag: tag.as_ref().map(wire::tag_bytes),
            ..Default::default()
        })
    }

    pub(super) async fn tags<A: RepoApi>(
        repo: &A,
        request: pb::TagsRequest,
    ) -> Answer<pb::TagsResponse> {
        let after = wire::maybe_ref_name(request.after.as_deref(), "after")?;
        let page = repo
            .tags(after.as_ref(), size(request.limit))
            .await
            .map_err(failed)?;
        Ok(wire::tags_message(&page))
    }

    pub(super) async fn tag_changesets<A: RepoApi>(
        repo: &A,
        request: pb::TagChangesetsRequest,
    ) -> Answer<pb::TagChangesetsResponse> {
        let after = wire::maybe_ref_name(request.after.as_deref(), "after")?;
        let page = repo
            .tag_changesets(after.as_ref(), size(request.limit))
            .await
            .map_err(failed)?;
        Ok(wire::tag_changesets_message(&page))
    }

    pub(super) async fn make_tag<A: RepoApi>(
        repo: &A,
        request: pb::MakeTagRequest,
    ) -> Answer<pb::MakeTagResponse> {
        let name = wire::ref_name(&request.name, "name")?;
        let tag = urd_engine::state::decode_tag(&tag_key(&name), &request.tag)
            .map_err(|error| Bad::new("tag", error))?;
        // A tag is kept as its bytes: other bytes for the same tag would be another value.
        if encode_tag(&tag) != request.tag {
            return Err(Bad::new("tag", "its bytes are not its canonical encoding").into());
        }
        repo.make_tag(&name, tag).await.map_err(failed)?;
        Ok(pb::MakeTagResponse::default())
    }

    pub(super) async fn declare_source<A: RepoApi>(
        repo: &A,
        request: pb::DeclareSourceRequest,
    ) -> Answer<pb::DeclareSourceResponse> {
        let source = wire::source_name(&request.source)?;
        let config = wire::hash(&request.config, "config")?;
        repo.declare_source(&source, config).await.map_err(failed)?;
        Ok(pb::DeclareSourceResponse::default())
    }

    pub(super) async fn declaration<A: RepoApi>(
        repo: &A,
        request: pb::DeclarationRequest,
    ) -> Answer<pb::DeclarationResponse> {
        let config = repo
            .declaration(&wire::source_name(&request.source)?)
            .await
            .map_err(failed)?;
        Ok(pb::DeclarationResponse {
            config: config.map(wire::hash_bytes),
            ..Default::default()
        })
    }

    pub(super) async fn map_ids<A: RepoApi>(
        repo: &A,
        request: pb::MapIdsRequest,
    ) -> Answer<pb::MapIdsResponse> {
        let source = wire::source_name(&request.source)?;
        let entries = request
            .entries
            .iter()
            .map(wire::map_entry)
            .collect::<Result<Vec<_>, Bad>>()?;
        repo.map_ids(&source, entries).await.map_err(failed)?;
        Ok(pb::MapIdsResponse::default())
    }

    pub(super) async fn mapped_ids<A: RepoApi>(
        repo: &A,
        request: pb::MappedIdsRequest,
    ) -> Answer<pb::MappedIdsResponse> {
        let source = wire::source_name(&request.source)?;
        let ids = request
            .ids
            .iter()
            .map(|id| wire::source_id(id, "ids"))
            .collect::<Result<Vec<_>, Bad>>()?;
        let changesets = repo.mapped_ids(&source, &ids).await.map_err(failed)?;
        Ok(pb::MappedIdsResponse {
            changesets: changesets.into_iter().map(wire::maybe_id_message).collect(),
            ..Default::default()
        })
    }

    pub(super) async fn find_mapped_ids<A: RepoApi>(
        repo: &A,
        request: pb::FindMappedIdsRequest,
    ) -> Answer<pb::FindMappedIdsResponse> {
        let source = wire::source_name(&request.source)?;
        let prefix = wire::source_id_prefix(&request.prefix)?;
        let found = repo
            .find_mapped_ids(&source, &prefix)
            .await
            .map_err(failed)?;
        Ok(wire::found_mapped_message(&found))
    }

    pub(super) async fn changesets<A: RepoApi>(
        repo: &A,
        request: pb::ChangesetsRequest,
    ) -> Answer<pb::ChangesetsResponse> {
        let ids = ids(&request.ids, "ids")?;
        let changesets = repo.changesets(&ids).await.map_err(failed)?;
        Ok(pb::ChangesetsResponse {
            changesets: changesets
                .iter()
                .map(|changeset| pb::MaybeChangeset {
                    changeset: changeset.as_ref().map(urd_types::object::Object::to_bytes),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        })
    }

    pub(super) async fn entry<A: RepoApi>(
        repo: &A,
        request: pb::EntryRequest,
    ) -> Answer<pb::EntryResponse> {
        let path = wire::path(&request.path, "path")?;
        let entry = repo
            .entry(id(&request.at, "at")?, &path)
            .await
            .map_err(failed)?;
        Ok(pb::EntryResponse {
            entry: entry
                .as_ref()
                .map_or_else(buffa::MessageField::none, |entry| {
                    buffa::MessageField::some(wire::entry_message(path.name(), entry))
                }),
            ..Default::default()
        })
    }

    pub(super) async fn list_dir<A: RepoApi>(
        repo: &A,
        request: pb::ListDirRequest,
    ) -> Answer<pb::ListDirResponse> {
        let dir = wire::maybe_path(request.dir.as_deref(), "dir")?;
        let after = wire::maybe_name(request.after.as_deref(), "after")?;
        let listing = repo
            .list_dir(
                id(&request.at, "at")?,
                dir.as_ref(),
                after.as_ref(),
                size(request.limit),
            )
            .await
            .map_err(failed)?;
        Ok(pb::ListDirResponse {
            listing: buffa::MessageField::some(wire::listing_message(&listing)),
            ..Default::default()
        })
    }

    pub(super) async fn root_tree<A: RepoApi>(
        repo: &A,
        request: pb::RootTreeRequest,
    ) -> Answer<pb::RootTreeResponse> {
        let tree = repo
            .root_tree(id(&request.at, "at")?)
            .await
            .map_err(failed)?;
        Ok(pb::RootTreeResponse {
            tree: id_bytes(tree),
            ..Default::default()
        })
    }

    pub(super) async fn git_tree<A: RepoApi>(
        repo: &A,
        request: pb::GitTreeRequest,
    ) -> Answer<pb::GitTreeResponse> {
        use pb::git_tree_response::Tree;
        let tree = repo
            .git_tree(id(&request.at, "at")?)
            .await
            .map_err(failed)?;
        Ok(pb::GitTreeResponse {
            tree: Some(match tree {
                Ok(oid) => Tree::Id(oid.as_bytes().to_vec()),
                Err(why) => Tree::None(Box::new(wire::no_git_tree_message(&why))),
            }),
            ..Default::default()
        })
    }

    pub(super) async fn list_tree<A: RepoApi>(
        repo: &A,
        request: pb::ListTreeRequest,
    ) -> Answer<pb::ListTreeResponse> {
        let after = wire::maybe_name(request.after.as_deref(), "after")?;
        let listing = repo
            .list_tree(
                id(&request.tree, "tree")?,
                after.as_ref(),
                size(request.limit),
            )
            .await
            .map_err(failed)?;
        Ok(pb::ListTreeResponse {
            listing: buffa::MessageField::some(wire::listing_message(&listing)),
            ..Default::default()
        })
    }

    pub(super) async fn find_changesets<A: RepoApi>(
        repo: &A,
        request: pb::FindChangesetsRequest,
    ) -> Answer<pb::FindChangesetsResponse> {
        let found = repo
            .find_changesets(&wire::id_prefix(&request.prefix)?)
            .await
            .map_err(failed)?;
        Ok(wire::found_message(&found))
    }

    pub(super) async fn history<A: RepoApi>(
        repo: &A,
        request: pb::HistoryRequest,
    ) -> Answer<pb::HistoryResponse> {
        let include = ids(&request.include, "include")?;
        let exclude = ids(&request.exclude, "exclude")?;
        let page = repo
            .history(&include, &exclude, size(request.limit))
            .await
            .map_err(failed)?;
        Ok(wire::history_message(&page))
    }

    pub(super) async fn is_ancestor<A: RepoApi>(
        repo: &A,
        request: pb::IsAncestorRequest,
    ) -> Answer<pb::IsAncestorResponse> {
        let ancestor = repo
            .is_ancestor(id(&request.ancestor, "ancestor")?, id(&request.of, "of")?)
            .await
            .map_err(failed)?;
        Ok(pb::IsAncestorResponse {
            ancestor,
            ..Default::default()
        })
    }

    pub(super) async fn merge_bases<A: RepoApi>(
        repo: &A,
        request: pb::MergeBasesRequest,
    ) -> Answer<pb::MergeBasesResponse> {
        let bases = repo
            .merge_bases(id(&request.a, "a")?, id(&request.b, "b")?)
            .await
            .map_err(failed)?;
        Ok(pb::MergeBasesResponse {
            bases: ids_bytes(&bases),
            ..Default::default()
        })
    }

    pub(super) async fn first_parent_ancestor<A: RepoApi>(
        repo: &A,
        request: pb::FirstParentAncestorRequest,
    ) -> Answer<pb::FirstParentAncestorResponse> {
        let ancestor = repo
            .first_parent_ancestor(id(&request.of, "of")?, request.n)
            .await
            .map_err(failed)?;
        Ok(pb::FirstParentAncestorResponse {
            ancestor: ancestor.map(id_bytes),
            ..Default::default()
        })
    }

    pub(super) async fn file_changes<A: RepoApi>(
        repo: &A,
        request: pb::FileChangesRequest,
    ) -> Answer<pb::FileChangesResponse> {
        let after = wire::maybe_path(request.after.as_deref(), "after")?;
        let page = repo
            .file_changes(id(&request.of, "of")?, after.as_ref(), size(request.limit))
            .await
            .map_err(failed)?;
        Ok(wire::changes_message(&page))
    }

    pub(super) async fn changed_files<A: RepoApi>(
        repo: &A,
        request: pb::ChangedFilesRequest,
    ) -> Answer<pb::ChangedFilesResponse> {
        let from = wire::maybe_id(request.from.as_deref(), "from")?;
        let to = wire::maybe_id(request.to.as_deref(), "to")?;
        let after = wire::maybe_path(request.after.as_deref(), "after")?;
        let page = repo
            .changed_files(from, to, after.as_ref(), size(request.limit))
            .await
            .map_err(failed)?;
        Ok(wire::files_message(&page))
    }

    pub(super) async fn read_conflict<A: RepoApi>(
        repo: &A,
        request: pb::ReadConflictRequest,
    ) -> Answer<pb::ReadConflictResponse> {
        let ns = wire::namespace(request.region.as_deref())?;
        let conflict = repo
            .read_conflict_in(&ns, id(&request.id, "id")?)
            .await
            .map_err(failed)?;
        Ok(pb::ReadConflictResponse {
            conflict: conflict.map(|conflict| urd_types::object::Object::to_bytes(&conflict)),
            ..Default::default()
        })
    }

    pub(super) async fn conflicts<A: RepoApi>(
        repo: &A,
        request: pb::ConflictsRequest,
    ) -> Answer<pb::ConflictsResponse> {
        let at = id(&request.changeset, "changeset")?;
        let conflicts = repo.conflicts(at).await.map_err(failed)?;
        Ok(pb::ConflictsResponse {
            conflicts: conflicts
                .iter()
                .map(|held| pb::ConflictAt {
                    path: held.path.as_str().to_owned(),
                    conflict: held.conflict.hash().as_bytes().to_vec(),
                    why: held
                        .why
                        .iter()
                        .map(crate::landing::other_change_message)
                        .collect(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        })
    }
}
