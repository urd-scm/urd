//! The log of calls: one line per call, at its end, through `tracing`, with the repository,
//! the method, the duration, the outcome, and the bytes of the request's and the answer's
//! bodies.
//!
//! [`Logged`] wraps the whole HTTP service of a listener, so it sees each request as it
//! came, the repository still in its path, and each answer as it leaves, whatever answered
//! it: a repository, a refusal of the limits, the time limit, the framework. The outcome is
//! the call's code, as Connect names it (`ok`, `not_found`, `resource_exhausted`, ...):
//! from the `grpc-status` of a gRPC or gRPC-Web answer, in its headers or its trailers, or
//! from the status and the error of a Connect answer. A call whose client went away before
//! its answer ended is `canceled`.
//!
//! It also gives the interceptors the repository of each call ([`CallName`]), which the
//! service no longer sees in the path.

use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};

use bytes::Bytes;
use http::{Request, Response, StatusCode};
use http_body::{Body, Frame, SizeHint};
use tokio::time::Instant;
use tower::ServiceExt as _;

/// The repository and the method of a call, from the path of its request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CallName {
    /// The repository: the path before the service, without its slashes at the ends; empty
    /// for a service of the server itself.
    pub(crate) repo: String,
    /// The method.
    pub(crate) method: String,
}

/// The call that `path` names, `/<repository>/<package.Service>/<Method>` or
/// `/<package.Service>/<Method>`; `None` for a path that names no method of a service.
pub(crate) fn call_name(path: &str) -> Option<CallName> {
    let (before, method) = path.rsplit_once('/')?;
    let (repo, service) = before.rsplit_once('/')?;
    if method.is_empty() || !service.contains('.') {
        return None;
    }
    Some(CallName {
        repo: repo.trim_start_matches('/').to_owned(),
        method: method.to_owned(),
    })
}

/// The HTTP service `inner`, its calls logged.
#[derive(Clone)]
pub(crate) struct Logged<S> {
    inner: S,
}

impl<S> Logged<S> {
    pub(crate) fn new(inner: S) -> Self {
        Self { inner }
    }
}

impl<S, B> tower::Service<Request<B>> for Logged<S>
where
    S: tower::Service<
            Request<Counted<B>>,
            Response = Response<axum::body::Body>,
            Error = Infallible,
        > + Clone
        + Send
        + 'static,
    S::Future: Send,
    B: Body<Data = Bytes> + Send + 'static,
{
    type Response = Response<LoggedBody>;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Infallible>> + Send>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, mut request: Request<B>) -> Self::Future {
        let name = call_name(request.uri().path());
        if let Some(name) = &name {
            request.extensions_mut().insert(name.clone());
        }
        let received = Arc::new(AtomicU64::new(0));
        let request = request.map(|inner| Counted {
            inner,
            count: Arc::clone(&received),
        });
        let record = name.map(|name| Record::new(name, received));
        let inner = self.inner.clone();
        Box::pin(async move {
            let mut record = record;
            let Ok(response) = inner.oneshot(request).await;
            let (parts, body) = response.into_parts();
            if let Some(record) = &mut record {
                record.answered(&parts);
            }
            Ok(Response::from_parts(
                parts,
                LoggedBody {
                    inner: body,
                    record,
                },
            ))
        })
    }
}

/// A request's body, whose bytes are counted as they are read.
pub(crate) struct Counted<B> {
    inner: B,
    count: Arc<AtomicU64>,
}

impl<B: Body<Data = Bytes> + Unpin> Body for Counted<B> {
    type Data = Bytes;
    type Error = B::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, B::Error>>> {
        let polled = Pin::new(&mut self.inner).poll_frame(cx);
        if let Poll::Ready(Some(Ok(frame))) = &polled
            && let Some(data) = frame.data_ref()
        {
            self.count.fetch_add(data.len() as u64, Ordering::Relaxed);
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

/// An answer's body, which logs its call when it ends, or when it is dropped before.
pub(crate) struct LoggedBody {
    inner: axum::body::Body,
    record: Option<Record>,
}

impl Body for LoggedBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        let polled = Pin::new(&mut self.inner).poll_frame(cx);
        if let Some(record) = &mut self.record {
            match &polled {
                Poll::Ready(Some(Ok(frame))) => {
                    if let Some(data) = frame.data_ref() {
                        record.sent(data);
                    } else if let Some(trailers) = frame.trailers_ref() {
                        record.trailers(trailers);
                    }
                }
                Poll::Ready(None) => record.finish(None),
                Poll::Ready(Some(Err(_))) => record.finish(Some("canceled")),
                Poll::Pending => {}
            }
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

/// The most bytes kept of an answer's body to find its outcome in: the start of a Connect
/// error, the end of a gRPC-Web answer.
const KEPT: usize = 512;

/// What is known of a call, until its line is written.
struct Record {
    name: CallName,
    start: Instant,
    received: Arc<AtomicU64>,
    sent: u64,
    /// The outcome, once known.
    outcome: Option<String>,
    /// How the outcome is found in the body, if it is.
    look: Look,
    kept: Vec<u8>,
    done: bool,
}

/// Where the outcome of a call is, when its headers do not say it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Look {
    /// Nowhere else: it is known, or the answer's trailers give it.
    Nowhere,
    /// In the JSON of a Connect error, at the start of the body.
    ConnectError,
    /// In the trailers of gRPC-Web, at the end of the body.
    GrpcWebTrailers,
}

impl Record {
    fn new(name: CallName, received: Arc<AtomicU64>) -> Self {
        Self {
            name,
            start: Instant::now(),
            received,
            sent: 0,
            outcome: None,
            look: Look::Nowhere,
            kept: Vec::new(),
            done: false,
        }
    }

    /// Takes what the headers of the answer say of the outcome.
    fn answered(&mut self, parts: &http::response::Parts) {
        if let Some(code) = parts.headers.get("grpc-status") {
            self.outcome = Some(grpc_code(code.as_bytes()));
            return;
        }
        let content_type = parts
            .headers
            .get(http::header::CONTENT_TYPE)
            .map_or(&b""[..], http::HeaderValue::as_bytes);
        if content_type.starts_with(b"application/grpc-web") {
            self.look = Look::GrpcWebTrailers;
        } else if content_type.starts_with(b"application/grpc") {
            // In the trailers.
        } else if parts.status == StatusCode::OK {
            self.outcome = Some("ok".to_owned());
        } else {
            self.look = Look::ConnectError;
            self.outcome = Some(format!("http {}", parts.status.as_u16()));
        }
    }

    /// Counts `data`, sent, and keeps what tells the outcome.
    fn sent(&mut self, data: &Bytes) {
        self.sent += data.len() as u64;
        match self.look {
            Look::Nowhere => {}
            Look::ConnectError => {
                let room = KEPT.saturating_sub(self.kept.len());
                self.kept.extend_from_slice(&data[..data.len().min(room)]);
            }
            Look::GrpcWebTrailers => {
                self.kept.extend_from_slice(data);
                let excess = self.kept.len().saturating_sub(KEPT);
                self.kept.drain(..excess);
            }
        }
    }

    /// Takes the outcome from the trailers of a gRPC answer.
    fn trailers(&mut self, trailers: &http::HeaderMap) {
        if let Some(code) = trailers.get("grpc-status") {
            self.outcome = Some(grpc_code(code.as_bytes()));
        }
    }

    /// Writes the line of the call, its outcome `outcome` if given.
    fn finish(&mut self, outcome: Option<&str>) {
        if self.done {
            return;
        }
        self.done = true;
        let found = match self.look {
            Look::Nowhere => None,
            Look::ConnectError => connect_code(&self.kept),
            Look::GrpcWebTrailers => grpc_web_code(&self.kept),
        };
        let outcome = outcome
            .map(str::to_owned)
            .or(found)
            .or_else(|| self.outcome.clone())
            .unwrap_or_else(|| "ok".to_owned());
        let repo = if self.name.repo.is_empty() {
            "-"
        } else {
            self.name.repo.as_str()
        };
        let micros = self.start.elapsed().as_micros();
        tracing::info!(
            target: "urdd::call",
            repo,
            method = self.name.method.as_str(),
            ms = %format_args!("{}.{:03}", micros / 1000, micros % 1000),
            outcome = outcome.as_str(),
            bytes_in = self.received.load(Ordering::Relaxed),
            bytes_out = self.sent,
            "call"
        );
    }
}

impl Drop for Record {
    fn drop(&mut self) {
        self.finish(Some("canceled"));
    }
}

/// The name Connect gives the gRPC code `code`.
fn grpc_code(code: &[u8]) -> String {
    const NAMES: [&str; 17] = [
        "ok",
        "canceled",
        "unknown",
        "invalid_argument",
        "deadline_exceeded",
        "not_found",
        "already_exists",
        "permission_denied",
        "resource_exhausted",
        "failed_precondition",
        "aborted",
        "out_of_range",
        "unimplemented",
        "internal",
        "unavailable",
        "data_loss",
        "unauthenticated",
    ];
    std::str::from_utf8(code)
        .ok()
        .and_then(|code| code.trim().parse::<usize>().ok())
        .and_then(|code| NAMES.get(code))
        .map_or_else(
            || format!("grpc {}", String::from_utf8_lossy(code)),
            |name| (*name).to_owned(),
        )
}

/// The code of the Connect error whose JSON starts with `kept`.
fn connect_code(kept: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(kept).ok()?;
    let after = &text[text.find("\"code\"")? + "\"code\"".len()..];
    let after = after.trim_start().strip_prefix(':')?.trim_start();
    let after = after.strip_prefix('"')?;
    let code = &after[..after.find('"')?];
    code.bytes()
        .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
        .then(|| code.to_owned())
}

/// The code in the trailers of a gRPC-Web answer that ends with `kept`.
fn grpc_web_code(kept: &[u8]) -> Option<String> {
    let at = kept
        .windows(b"grpc-status:".len())
        .rposition(|window| window.eq_ignore_ascii_case(b"grpc-status:"))?;
    let rest = &kept[at + b"grpc-status:".len()..];
    let end = rest
        .iter()
        .position(|byte| *byte == b'\r' || *byte == b'\n')
        .unwrap_or(rest.len());
    Some(grpc_code(&rest[..end]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_call_is_named_by_its_path() {
        let name = |repo: &str, method: &str| {
            Some(CallName {
                repo: repo.to_owned(),
                method: method.to_owned(),
            })
        };
        assert_eq!(
            call_name("/mono/urd.repo.v1.Repo/HasContents"),
            name("mono", "HasContents")
        );
        assert_eq!(
            call_name("/team/project/urd.repo.v1.Repo/Refs"),
            name("team/project", "Refs")
        );
        assert_eq!(
            call_name("/urd.admin.v1.Admin/ListRepositories"),
            name("", "ListRepositories")
        );
        assert_eq!(call_name("/healthz"), None);
        assert_eq!(call_name("/"), None);
        assert_eq!(call_name("/a/b/"), None);
        // No method, or no service.
        assert_eq!(call_name("/mono/urd.repo.v1.Repo/"), None);
        assert_eq!(call_name("/mono/Repo"), None);
    }

    #[test]
    fn the_outcome_is_read_from_each_protocol() {
        assert_eq!(grpc_code(b"8"), "resource_exhausted");
        assert_eq!(grpc_code(b"0"), "ok");
        assert_eq!(grpc_code(b"99"), "grpc 99");
        assert_eq!(
            connect_code(br#"{"code":"deadline_exceeded","message":"x"}"#).as_deref(),
            Some("deadline_exceeded")
        );
        assert_eq!(
            connect_code(br#"{ "code" : "not_found" }"#).as_deref(),
            Some("not_found")
        );
        assert_eq!(connect_code(b"garbage"), None);
        assert_eq!(
            grpc_web_code(b"\x80\0\0\0\x20grpc-status:5\r\ngrpc-message:no\r\n").as_deref(),
            Some("not_found")
        );
    }

    /// What `work` logs, as the server writes it.
    fn logged(work: impl FnOnce()) -> String {
        let written = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&written);
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || Sink(Arc::clone(&sink)))
            .with_ansi(false)
            .finish();
        tracing::subscriber::with_default(subscriber, work);
        let bytes = written
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        String::from_utf8(bytes).unwrap()
    }

    /// Where [`logged`] writes.
    struct Sink(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Sink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn named(repo: &str, method: &str) -> CallName {
        CallName {
            repo: repo.to_owned(),
            method: method.to_owned(),
        }
    }

    /// The parts of an answer of `status` whose content type is `content_type`.
    fn parts(status: StatusCode, content_type: &str) -> http::response::Parts {
        let (parts, ()) = Response::builder()
            .status(status)
            .header(http::header::CONTENT_TYPE, content_type)
            .body(())
            .unwrap()
            .into_parts();
        parts
    }

    #[test]
    fn a_line_counts_the_bytes_each_way_and_takes_the_outcome_from_the_trailers() {
        let text = logged(|| {
            let mut record = Record::new(named("mono", "Fetch"), Arc::new(AtomicU64::new(7)));
            record.answered(&parts(StatusCode::OK, "application/grpc+proto"));
            record.sent(&Bytes::from_static(b"abc"));
            record.sent(&Bytes::from_static(b"de"));
            let mut trailers = http::HeaderMap::new();
            trailers.insert("grpc-status", http::HeaderValue::from_static("5"));
            record.trailers(&trailers);
            record.finish(None);
            // One line per call: its end is not logged again.
            drop(record);
        });
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 1, "{text}");
        for part in [
            "repo=\"mono\"",
            "method=\"Fetch\"",
            "outcome=\"not_found\"",
            "bytes_in=7",
            "bytes_out=5",
        ] {
            assert!(lines[0].contains(part), "{part} missing from {}", lines[0]);
        }
    }

    #[test]
    fn a_call_dropped_before_its_end_is_canceled() {
        let text = logged(|| {
            let mut record = Record::new(named("", "ListRepositories"), Arc::default());
            record.answered(&parts(StatusCode::OK, "application/proto"));
            record.sent(&Bytes::from_static(b"abc"));
            drop(record);
        });
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 1, "{text}");
        for part in ["repo=\"-\"", "outcome=\"canceled\"", "bytes_out=3"] {
            assert!(lines[0].contains(part), "{part} missing from {}", lines[0]);
        }
    }

    #[test]
    fn a_body_counted_or_logged_ends_and_is_as_long_as_the_body_it_wraps() {
        let counted = |inner| Counted {
            inner,
            count: Arc::default(),
        };
        let answer = |inner| LoggedBody {
            inner,
            record: None,
        };
        let full = || axum::body::Body::from("ok\n");
        let empty = axum::body::Body::empty;
        assert_eq!(counted(full()).size_hint().exact(), Some(3));
        assert!(!counted(full()).is_end_stream());
        assert_eq!(counted(empty()).size_hint().exact(), Some(0));
        assert!(counted(empty()).is_end_stream());
        assert_eq!(answer(full()).size_hint().exact(), Some(3));
        assert!(!answer(full()).is_end_stream());
        assert_eq!(answer(empty()).size_hint().exact(), Some(0));
        assert!(answer(empty()).is_end_stream());
    }
}
