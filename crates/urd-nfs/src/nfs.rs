//! The procedures of NFS version 3 (RFC 1813), each answered by the calls of the core.

use urd_env::{Env, FileOf};
use urd_vfs::{Overlay, Source};

use crate::proto::Status;
use crate::request::Request;
use crate::rpc::AuthSys;
use crate::server::Server;
use crate::xdr::Enc;

impl<E: Env, S: Source, O: Overlay<File = FileOf<E>>> Server<E, S, O> {
    /// Answers `request`, the reply's result written to `e` after its header.
    pub(crate) async fn nfs(&self, request: &Request<'_>, _caller: &AuthSys, e: &mut Enc) {
        if !matches!(request, Request::Null) {
            e.u32(Status::NotSupp.code());
        }
    }
}
