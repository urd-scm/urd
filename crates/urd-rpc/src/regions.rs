//! The service of the regions, `urd.regions.v1.Regions`: the region calls of a repository's
//! interface ([`RepoApi::regions`] and the rest), served beside its service, by the same
//! router and handlers, and asked by [`RemoteClient`](crate::RemoteClient).
//!
//! What each call needs is in [`CLASSES`](crate::CLASSES): listing and showing read,
//! setting, removing and the log administer. A server whose repository acts for the caller
//! ([`Resolve::resolve_for`]) logs each change with the caller's user.

use std::collections::BTreeSet;
use std::future::Future;

use connectrpc::{ConnectError, RequestContext, Response, ServiceRequest, ServiceResult};
use urd_engine::{
    CopyProgress, Error, Region, RegionAccess, RegionChange, RegionLogPage, RegionMap, RegionState,
    RepoApi,
};
use urd_proto::regions::v1 as pr;
use urd_store::RegionId;

use crate::client::RemoteClient;
use crate::errors::{malformed, to_connect};
use crate::server::{Handlers, Resolve};
use crate::wire::{self, Bad, Read, size};

/// The trait of the service, one method per call, each handed to the function of the same
/// name in [`calls`].
macro_rules! handlers {
    ($($method:ident: $request:ident => $response:ident,)*) => {
        #[allow(refining_impl_trait, reason = "each answer is of the call's own message")]
        impl<R: Resolve> pr::Regions for Handlers<R> {
            $(
                fn $method(
                    &self,
                    ctx: RequestContext,
                    request: ServiceRequest<'_, pr::$request>,
                ) -> impl Future<Output = ServiceResult<pr::$response>> + Send {
                    let request = request.to_owned_message();
                    async move {
                        let repo = self.repo(&ctx)?;
                        Response::ok(calls::$method(&*repo, request).await?)
                    }
                }
            )*
        }
    };
}

handlers! {
    list: ListRequest => ListResponse,
    show: ShowRequest => ShowResponse,
    set: SetRequest => SetResponse,
    remove: RemoveRequest => RemoveResponse,
    log: LogRequest => LogResponse,
}

/// Each call: its request read, the repository asked, its answer written.
mod calls {
    use super::{
        ConnectError, RepoApi, access_message, change_message, region, region_message, size,
        to_connect, wire,
    };
    use urd_proto::regions::v1 as pr;

    /// What a call gives.
    type Answer<T> = Result<T, ConnectError>;

    pub(super) async fn list<A: RepoApi>(repo: &A, _: pr::ListRequest) -> Answer<pr::ListResponse> {
        let access = repo
            .region_access()
            .await
            .map_err(|error| to_connect(&error))?;
        Ok(access_message(&access))
    }

    pub(super) async fn show<A: RepoApi>(
        repo: &A,
        request: pr::ShowRequest,
    ) -> Answer<pr::ShowResponse> {
        let id = wire::region(&request.id)?;
        let found = repo.region(&id).await.map_err(|error| to_connect(&error))?;
        Ok(pr::ShowResponse {
            region: found
                .as_ref()
                .map(region_message)
                .map_or_else(buffa::MessageField::none, buffa::MessageField::some),
            ..Default::default()
        })
    }

    pub(super) async fn set<A: RepoApi>(
        repo: &A,
        request: pr::SetRequest,
    ) -> Answer<pr::SetResponse> {
        let asked = request
            .region
            .as_option()
            .ok_or_else(|| wire::Bad::missing("region"))?;
        let asked = region(asked)?;
        let set = repo
            .set_region(&asked)
            .await
            .map_err(|error| to_connect(&error))?;
        Ok(pr::SetResponse {
            region: buffa::MessageField::some(region_message(&set)),
            ..Default::default()
        })
    }

    pub(super) async fn remove<A: RepoApi>(
        repo: &A,
        request: pr::RemoveRequest,
    ) -> Answer<pr::RemoveResponse> {
        let id = wire::region(&request.id)?;
        repo.remove_region(&id)
            .await
            .map_err(|error| to_connect(&error))?;
        Ok(pr::RemoveResponse::default())
    }

    pub(super) async fn log<A: RepoApi>(
        repo: &A,
        request: pr::LogRequest,
    ) -> Answer<pr::LogResponse> {
        let id = request.id.as_deref().map(wire::region).transpose()?;
        let page = repo
            .region_log(id.as_ref(), request.after, size(request.limit))
            .await
            .map_err(|error| to_connect(&error))?;
        Ok(pr::LogResponse {
            changes: page.changes.iter().map(change_message).collect(),
            more: page.more,
            ..Default::default()
        })
    }
}

/// A region, for the wire.
fn region_message(region: &Region) -> pr::Region {
    let (state, progress) = match region.state {
        RegionState::Active => (pr::RegionState::REGION_STATE_ACTIVE, None),
        RegionState::Copying(progress) => (
            pr::RegionState::REGION_STATE_COPYING,
            Some(pr::CopyProgress {
                changesets: progress.changesets,
                known: progress.known,
                copied: progress.copied,
                withdrawing: progress.withdrawing,
                ..Default::default()
            }),
        ),
    };
    pr::Region {
        id: region.id.as_str().to_owned(),
        folder: region.folder.as_str().to_owned(),
        readers: region.readers.iter().cloned().collect(),
        writers: region.writers.iter().cloned().collect(),
        state: buffa::EnumValue::Known(state),
        progress: progress.map_or_else(buffa::MessageField::none, buffa::MessageField::some),
        ..Default::default()
    }
}

/// A region, from the wire. A region copying without its progress has made none yet; the
/// progress of an active one means nothing. A state this version does not know, of a later
/// server, is taken as copying: not active yet.
fn region(message: &pr::Region) -> Read<Region> {
    let state = match message.state {
        buffa::EnumValue::Known(pr::RegionState::REGION_STATE_ACTIVE) => RegionState::Active,
        buffa::EnumValue::Known(pr::RegionState::REGION_STATE_COPYING)
        | buffa::EnumValue::Unknown(_) => {
            let progress =
                message
                    .progress
                    .as_option()
                    .map_or_else(CopyProgress::default, |progress| CopyProgress {
                        changesets: progress.changesets,
                        known: progress.known,
                        copied: progress.copied,
                        withdrawing: progress.withdrawing,
                    });
            RegionState::Copying(progress)
        }
    };
    Ok(Region {
        id: wire::region(&message.id)?,
        folder: wire::path(&message.folder, "folder")?,
        readers: message.readers.iter().cloned().collect(),
        writers: message.writers.iter().cloned().collect(),
        state,
    })
}

/// A region that may be absent, from the wire.
fn maybe_region<P: buffa::ProtoBox<pr::Region>>(
    field: &buffa::MessageField<pr::Region, P>,
) -> Read<Option<Region>> {
    field.as_option().map(region).transpose()
}

/// Every region, for the wire, with whether the caller reads and writes each.
fn access_message(access: &RegionAccess) -> pr::ListResponse {
    let region = |region: &Region| pr::Region {
        reads: access.reads.contains(&region.id),
        writes: access.writes.contains(&region.id),
        ..region_message(region)
    };
    pr::ListResponse {
        regions: access.map.regions().into_iter().map(region).collect(),
        ..Default::default()
    }
}

/// A change of a region, for the wire.
fn change_message(change: &RegionChange) -> pr::Change {
    let some = |region: &Option<Region>| {
        region
            .as_ref()
            .map(region_message)
            .map_or_else(buffa::MessageField::none, buffa::MessageField::some)
    };
    pr::Change {
        sequence: change.sequence,
        millis: change.millis,
        by: change.by.clone(),
        id: change.region.as_str().to_owned(),
        before: some(&change.before),
        after: some(&change.after),
        ..Default::default()
    }
}

/// A change of a region, from the wire: with a region before or after, each of its id.
fn change(message: &pr::Change) -> Read<RegionChange> {
    let id = wire::region(&message.id)?;
    let before = maybe_region(&message.before)?;
    let after = maybe_region(&message.after)?;
    let of_id = |found: &Option<Region>| found.as_ref().is_none_or(|found| found.id == id);
    if (before.is_none() && after.is_none()) || !of_id(&before) || !of_id(&after) {
        return Err(Bad::new(
            "change",
            "a change holds the region before or after it, of its own id",
        ));
    }
    Ok(RegionChange {
        sequence: message.sequence,
        millis: message.millis,
        by: message.by.clone(),
        region: id,
        before,
        after,
    })
}

/// What reading an answer gives: an answer that does not read is a failure of transport.
fn answer<T>(read: Read<T>) -> Result<T, Error> {
    read.map_err(|bad| malformed(&bad))
}

impl RemoteClient {
    /// The client of the service of regions, over this client's connection.
    fn regions_client(&self) -> pr::RegionsClient<connectrpc::client::SharedHttp2Connection> {
        pr::RegionsClient::new(self.connection(), self.config())
    }

    /// [`RepoApi::regions`], asked of the server.
    pub(crate) async fn list_regions(&self) -> Result<RegionMap, Error> {
        Ok(self.list_access().await?.map)
    }

    /// [`RepoApi::region_access`], asked of the server: the regions, with whether the
    /// caller reads and writes each, as the server says.
    pub(crate) async fn list_access(&self) -> Result<RegionAccess, Error> {
        let client = self.regions_client();
        let answer = self
            .call(client.list_with_options(pr::ListRequest::default(), self.options()))
            .await?
            .into_owned();
        let mut access = RegionAccess::default();
        let mut regions = Vec::with_capacity(answer.regions.len());
        for message in &answer.regions {
            let read = self::answer(region(message))?;
            if message.reads {
                access.reads.insert(read.id.clone());
            }
            if message.writes {
                access.writes.insert(read.id.clone());
            }
            regions.push(read);
        }
        let count = regions.len();
        let map: RegionMap = regions.into_iter().map(Region::normalized).collect();
        // Two regions of one id, or over one folder, would leave one out of the map.
        let distinct: BTreeSet<&RegionId> = map.regions().into_iter().map(|r| &r.id).collect();
        if map.len() != count || distinct.len() != count {
            return Err(malformed(&Bad::new(
                "regions",
                "a repository has one region of each id, and one over each folder",
            )));
        }
        access.map = map;
        Ok(access)
    }

    /// [`RepoApi::region`], asked of the server.
    pub(crate) async fn show_region(&self, id: &RegionId) -> Result<Option<Region>, Error> {
        let client = self.regions_client();
        let request = pr::ShowRequest {
            id: id.as_str().to_owned(),
            ..Default::default()
        };
        let answer = self
            .call(client.show_with_options(request, self.options()))
            .await?
            .into_owned();
        self::answer(maybe_region(&answer.region))
    }

    /// [`RepoApi::set_region`], asked of the server.
    pub(crate) async fn set_region_remotely(&self, asked: &Region) -> Result<Region, Error> {
        let client = self.regions_client();
        let request = pr::SetRequest {
            region: buffa::MessageField::some(region_message(asked)),
            ..Default::default()
        };
        let answer = self
            .call(client.set_with_options(request, self.options()))
            .await?
            .into_owned();
        self::answer(maybe_region(&answer.region))?
            .ok_or_else(|| malformed(&Bad::missing("region")))
    }

    /// [`RepoApi::remove_region`], asked of the server.
    pub(crate) async fn remove_region_remotely(&self, id: &RegionId) -> Result<(), Error> {
        let client = self.regions_client();
        let request = pr::RemoveRequest {
            id: id.as_str().to_owned(),
            ..Default::default()
        };
        self.call(client.remove_with_options(request, self.options()))
            .await?;
        Ok(())
    }

    /// [`RepoApi::region_log`], asked of the server.
    pub(crate) async fn region_log_remotely(
        &self,
        id: Option<&RegionId>,
        after: Option<u64>,
        limit: usize,
    ) -> Result<RegionLogPage, Error> {
        let client = self.regions_client();
        let request = pr::LogRequest {
            id: id.map(|id| id.as_str().to_owned()),
            after,
            limit: wire::count(limit),
            ..Default::default()
        };
        let answer = self
            .call(client.log_with_options(request, self.options()))
            .await?
            .into_owned();
        let changes = answer
            .changes
            .iter()
            .map(|message| self::answer(change(message)))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(RegionLogPage {
            changes,
            more: answer.more,
        })
    }
}
