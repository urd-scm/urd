//! The daemon's own service, `urd.node.v1.Workspaces`, over its working copies.

use std::sync::Arc;

use connectrpc::{PreEncoded, RequestContext, Response, ServiceRequest, ServiceResult};
use urd_env::Env;
use urd_proto::node::v1 as pn;
use urd_types::changeset::FileKind;
use urd_vfs::{Change, Conflict, ConflictKind, FileInfo};

use super::Workspaces;

/// The service of the working copies of a daemon.
pub(crate) struct WorkspaceService<E: Env> {
    pub(crate) workspaces: Arc<Workspaces<E>>,
}

#[allow(
    refining_impl_trait,
    reason = "each answer is of the call's own message"
)]
impl<E: Env> pn::Workspaces for WorkspaceService<E> {
    async fn mount(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, pn::MountRequest>,
    ) -> ServiceResult<pn::MountResponse> {
        self.workspaces.ready().await;
        let workspace = self.workspaces.mount(request.to_owned_message()).await?;
        Response::ok(pn::MountResponse {
            workspace: buffa::MessageField::some(workspace),
            ..Default::default()
        })
    }

    async fn unmount(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, pn::UnmountRequest>,
    ) -> ServiceResult<pn::UnmountResponse> {
        self.workspaces.ready().await;
        let lazily = self.workspaces.unmount(&request.to_owned_message()).await?;
        Response::ok(pn::UnmountResponse {
            lazily,
            ..Default::default()
        })
    }

    async fn status(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, pn::StatusRequest>,
    ) -> ServiceResult<PreEncoded<pn::StatusResponse>> {
        self.workspaces.ready().await;
        Response::ok(self.workspaces.status(&request.to_owned_message()).await?)
    }

    async fn list(
        &self,
        _ctx: RequestContext,
        _request: ServiceRequest<'_, pn::ListRequest>,
    ) -> ServiceResult<pn::ListResponse> {
        self.workspaces.ready().await;
        Response::ok(pn::ListResponse {
            workspaces: self.workspaces.list().await,
            syntax_off: self.workspaces.syntax_off().await.unwrap_or_default(),
            ..Default::default()
        })
    }

    async fn commit(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, pn::CommitRequest>,
    ) -> ServiceResult<pn::CommitResponse> {
        self.workspaces.ready().await;
        let request = request.to_owned_message();
        // Boxed: a commit holds the calls of its server, which are large.
        let made = if request.amend {
            Box::pin(self.workspaces.amend(request)).await?
        } else {
            Box::pin(self.workspaces.commit(request)).await?
        };
        Response::ok(made)
    }

    async fn r#move(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, pn::MoveRequest>,
    ) -> ServiceResult<pn::MoveResponse> {
        self.workspaces.ready().await;
        let moved = Box::pin(self.workspaces.move_to(request.to_owned_message())).await?;
        Response::ok(moved)
    }

    async fn resolve(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, pn::ResolveRequest>,
    ) -> ServiceResult<pn::ResolveResponse> {
        self.workspaces.ready().await;
        // Boxed: a resolution holds the calls of its server, which are large.
        let resolved = Box::pin(self.workspaces.resolve(request.to_owned_message())).await?;
        Response::ok(resolved)
    }

    async fn redirect(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, pn::RedirectRequest>,
    ) -> ServiceResult<pn::RedirectResponse> {
        self.workspaces.ready().await;
        Response::ok(
            self.workspaces
                .redirect(&request.to_owned_message())
                .await?,
        )
    }

    async fn unredirect(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, pn::UnredirectRequest>,
    ) -> ServiceResult<pn::UnredirectResponse> {
        self.workspaces.ready().await;
        Response::ok(
            self.workspaces
                .unredirect(&request.to_owned_message())
                .await?,
        )
    }
}

/// A file whose conflicts the merge settled, as the protocol says it.
pub(super) fn resolved(resolved: &urd_vfs::Resolved) -> pn::Resolved {
    pn::Resolved {
        path: resolved.path.as_str().to_owned(),
        settled: resolved
            .settled
            .iter()
            .map(|settled| pn::Settled {
                step: settled.step.word().to_owned(),
                hunks: settled.hunks as u64,
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

/// A file to make again by a command, as the protocol says it.
pub(super) fn regenerate(regenerate: &urd_vfs::Regenerate) -> pn::Regenerate {
    pn::Regenerate {
        path: regenerate.path.as_str().to_owned(),
        program: regenerate.command.program.clone(),
        args: regenerate.command.args.clone(),
        ..Default::default()
    }
}

/// The message of a command a move's merges did not run, as the user does not allow it.
pub(super) fn refused(refused: &urd_vfs::Refused) -> pn::RefusedCommand {
    pn::RefusedCommand {
        path: refused.path.as_str().to_owned(),
        program: refused.command.program.clone(),
        args: refused.command.args.clone(),
        ..Default::default()
    }
}

/// The message of the conflict `conflict`.
pub(super) fn conflict(conflict: &Conflict) -> pn::Conflict {
    use pn::ConflictKind as K;
    pn::Conflict {
        path: conflict.path.as_str().to_owned(),
        kind: match conflict.kind {
            ConflictKind::Markers => K::CONFLICT_KIND_MARKERS,
            ConflictKind::Binary => K::CONFLICT_KIND_BINARY,
            ConflictKind::TooLarge => K::CONFLICT_KIND_TOO_LARGE,
            ConflictKind::Kind => K::CONFLICT_KIND_KIND,
            ConflictKind::Link => K::CONFLICT_KIND_LINK,
            ConflictKind::RemovedLocally => K::CONFLICT_KIND_REMOVED_LOCALLY,
            ConflictKind::RemovedInOther => K::CONFLICT_KIND_REMOVED_IN_OTHER,
            ConflictKind::LocalFileOtherDir => K::CONFLICT_KIND_LOCAL_FILE_OTHER_DIR,
            ConflictKind::LocalDirOtherFile => K::CONFLICT_KIND_LOCAL_DIR_OTHER_FILE,
            ConflictKind::Regenerate => K::CONFLICT_KIND_REGENERATE,
        }
        .into(),
        base: conflict.base.as_ref().map(state).into(),
        local: conflict.local.as_ref().map(state).into(),
        other: conflict.other.as_ref().map(state).into(),
        ..Default::default()
    }
}

/// The message of the change `change`.
pub(super) fn change(change: &Change) -> pn::Change {
    pn::Change {
        path: change.path.as_str().to_owned(),
        before: change.before.as_ref().map(state).into(),
        after: change.after.as_ref().map(state).into(),
        ..Default::default()
    }
}

/// The message of the file `info`.
fn state(info: &FileInfo) -> pn::FileState {
    pn::FileState {
        kind: match info.kind {
            FileKind::Regular => pn::FileKind::FILE_KIND_REGULAR,
            FileKind::Executable => pn::FileKind::FILE_KIND_EXECUTABLE,
            FileKind::Symlink => pn::FileKind::FILE_KIND_SYMLINK,
        }
        .into(),
        content: info.content.hash().as_bytes().to_vec(),
        size: info.size,
        ..Default::default()
    }
}
