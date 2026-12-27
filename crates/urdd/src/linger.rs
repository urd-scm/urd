//! The end of a connection that the server closes while its client may still be sending.
//!
//! A socket closed with bytes it has not read is reset rather than closed: the peer's
//! writes after fail, and on some systems (Windows) the peer's system drops what it had
//! received and its program had not read yet. So the answer to a call refused before its
//! body was read, as a call past a limit is, would be lost to a client that reads it a
//! moment too late.
//!
//! So a connection's stream is [`kept`]: once the server is done with it, if the client had
//! not ended its side, the server ends its own and [lingers](linger), reading what still
//! comes and throwing it away, until the client ends its side or the connection fails,
//! [`BYTES`] are read, [`TIME`] passes, or the server stops, whichever comes first; then it
//! closes the socket. A client can hold the server no longer than that once its connection
//! is closed, and makes it read no more.

use std::future::{Future, poll_fn};
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::oneshot;

/// The most bytes the server reads of a connection it closed, past which it closes the
/// socket, reset or not.
pub(crate) const BYTES: u64 = 4 << 20;

/// The longest the server reads a connection it closed, past which it closes the socket,
/// reset or not.
pub(crate) const TIME: Duration = Duration::from_secs(2);

/// The size of the buffer the bytes read after the close are thrown away from.
const BUFFER: usize = 16 << 10;

/// The stream `stream`, kept, and what gives it back once the kept stream is dropped, if
/// its client had not ended its side.
pub(crate) fn kept<S>(stream: S) -> (Kept<S>, Returned<S>) {
    let (back, returned) = oneshot::channel();
    let kept = Kept {
        stream: Some(stream),
        ended: false,
        shut: false,
        back: Some(back),
    };
    (kept, Returned(returned))
}

/// A connection's stream, which gives itself back when it is dropped, unless its client
/// ended its side or it failed.
pub(crate) struct Kept<S> {
    /// None once dropped.
    stream: Option<S>,
    /// Whether the client ended its side, or the stream failed: nothing more comes.
    ended: bool,
    /// Whether the server ended its side.
    shut: bool,
    back: Option<oneshot::Sender<Left<S>>>,
}

/// A stream the server is done with, whose client had not ended its side.
pub(crate) struct Left<S> {
    stream: S,
    /// Whether the server ended its side.
    shut: bool,
}

/// What gives back a [`Kept`] stream once it is dropped.
pub(crate) struct Returned<S>(oneshot::Receiver<Left<S>>);

impl<S> Returned<S> {
    /// The stream, if it was dropped and its client had not ended its side; none if it
    /// lives on (an upgraded connection holds it), or nothing more comes on it.
    pub(crate) fn take(mut self) -> Option<Left<S>> {
        self.0.try_recv().ok()
    }
}

impl<S> Kept<S> {
    /// Notes a failure of the stream, if `polled` is one: nothing more comes on it.
    fn note<T>(&mut self, polled: &Poll<io::Result<T>>) {
        if let Poll::Ready(Err(_)) = polled {
            self.ended = true;
        }
    }
}

/// The error of a kept stream used once dropped, which can't be.
fn gone() -> io::Error {
    io::Error::from(io::ErrorKind::NotConnected)
}

impl<S: AsyncRead + Unpin> AsyncRead for Kept<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = &mut *self;
        let Some(stream) = this.stream.as_mut() else {
            return Poll::Ready(Err(gone()));
        };
        let before = buf.filled().len();
        let room = buf.remaining() > 0;
        let polled = Pin::new(stream).poll_read(cx, buf);
        if matches!(polled, Poll::Ready(Ok(()))) && room && buf.filled().len() == before {
            this.ended = true;
        }
        this.note(&polled);
        polled
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Kept<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = &mut *self;
        let Some(stream) = this.stream.as_mut() else {
            return Poll::Ready(Err(gone()));
        };
        let polled = Pin::new(stream).poll_write(cx, buf);
        this.note(&polled);
        polled
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = &mut *self;
        let Some(stream) = this.stream.as_mut() else {
            return Poll::Ready(Err(gone()));
        };
        let polled = Pin::new(stream).poll_write_vectored(cx, bufs);
        this.note(&polled);
        polled
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.as_ref().is_some_and(S::is_write_vectored)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = &mut *self;
        let Some(stream) = this.stream.as_mut() else {
            return Poll::Ready(Err(gone()));
        };
        let polled = Pin::new(stream).poll_flush(cx);
        this.note(&polled);
        polled
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = &mut *self;
        let Some(stream) = this.stream.as_mut() else {
            return Poll::Ready(Err(gone()));
        };
        let polled = Pin::new(stream).poll_shutdown(cx);
        if matches!(polled, Poll::Ready(Ok(()))) {
            this.shut = true;
        }
        this.note(&polled);
        polled
    }
}

impl<S> Drop for Kept<S> {
    fn drop(&mut self) {
        if let (Some(stream), Some(back)) = (self.stream.take(), self.back.take())
            && !self.ended
        {
            // Not taken if the connection's task is gone: the stream is closed then.
            let _ = back.send(Left {
                stream,
                shut: self.shut,
            });
        }
    }
}

/// Ends the server's side of `left` if it is not yet, then reads what comes and throws it
/// away, as the [module](self) says: until the client ends its side or the connection fails,
/// [`BYTES`] are read, [`TIME`] passes, or `stop` resolves.
pub(crate) async fn linger<S>(left: Left<S>, stop: impl Future<Output = ()>)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    within(left, BYTES, TIME, stop).await;
}

/// [`linger`], within `bytes` and `time`.
async fn within<S>(left: Left<S>, bytes: u64, time: Duration, stop: impl Future<Output = ()>)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let Left { mut stream, shut } = left;
    let drained = async {
        // The end of the server's side tells the client its answer is whole.
        if !shut
            && poll_fn(|cx| Pin::new(&mut stream).poll_shutdown(cx))
                .await
                .is_err()
        {
            return;
        }
        let mut buffer = vec![0; BUFFER];
        let mut read = 0;
        while read < bytes {
            let mut unread = ReadBuf::new(&mut buffer);
            match poll_fn(|cx| Pin::new(&mut stream).poll_read(cx, &mut unread)).await {
                Ok(()) if !unread.filled().is_empty() => read += unread.filled().len() as u64,
                // The client ended its side, or the connection failed.
                _ => return,
            }
        }
    };
    tokio::select! {
        biased;
        () = stop => {}
        () = tokio::time::sleep(time) => {}
        () = drained => {}
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, duplex};

    use super::*;

    /// The stream `server`, kept, dropped and given back, as the server leaves a connection
    /// it closes before its client ends its side.
    fn left(server: DuplexStream) -> Left<DuplexStream> {
        let (kept, returned) = kept(server);
        drop(kept);
        returned.take().unwrap()
    }

    #[tokio::test]
    async fn a_stream_whose_client_ended_its_side_is_not_given_back() {
        let (server, client) = duplex(64);
        let (mut kept, returned) = kept(server);
        drop(client);
        let mut byte = [0];
        assert_eq!(kept.read(&mut byte).await.unwrap(), 0);
        drop(kept);
        assert!(returned.take().is_none());
    }

    #[tokio::test]
    async fn a_stream_whose_client_had_not_ended_its_side_is_given_back_with_its_shutdown() {
        let (server, _client) = duplex(64);
        let (mut kept, returned) = kept(server);
        kept.shutdown().await.unwrap();
        drop(kept);
        assert!(returned.take().unwrap().shut);

        let (server, _client) = duplex(64);
        assert!(!left(server).shut);
    }

    #[test]
    fn a_stream_that_lives_on_is_not_given_back() {
        let (server, _client) = duplex(64);
        let (_kept, returned) = kept(server);
        assert!(returned.take().is_none());
    }

    #[tokio::test]
    async fn a_linger_ends_the_servers_side_and_reads_until_the_client_ends_its_own() {
        let (server, mut client) = duplex(64);
        let lingering = tokio::spawn(within(left(server), BYTES, TIME, std::future::pending()));
        // The client reads the end of the server's side, and may still write, all of it read.
        let mut rest = Vec::new();
        client.read_to_end(&mut rest).await.unwrap();
        assert_eq!(rest, b"");
        client.write_all(&[7; 1000]).await.unwrap();
        drop(client);
        tokio::time::timeout(Duration::from_secs(1), lingering)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn a_linger_reads_no_more_than_its_bytes() {
        let (server, mut client) = duplex(1024);
        let lingering = tokio::spawn(within(left(server), 4096, TIME, std::future::pending()));
        // The client sends on and on: past the bytes and what the pipe holds, its writes fail,
        // the server's side closed.
        let sent = tokio::time::timeout(Duration::from_secs(1), async {
            let mut sent = 0;
            while client.write_all(&[7; 512]).await.is_ok() {
                sent += 512;
            }
            sent
        })
        .await
        .unwrap();
        assert!((4096 - 512..=4096 + 2048).contains(&sent), "{sent}");
        tokio::time::timeout(Duration::from_secs(1), lingering)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn a_linger_lasts_no_longer_than_its_time() {
        let (server, _client) = duplex(64);
        let time = Duration::from_millis(50);
        let started = tokio::time::Instant::now();
        tokio::time::timeout(
            Duration::from_secs(1),
            within(left(server), BYTES, time, std::future::pending()),
        )
        .await
        .unwrap();
        assert!(started.elapsed() >= time);
    }

    #[tokio::test]
    async fn a_linger_ends_at_the_stop() {
        let (server, _client) = duplex(64);
        tokio::time::timeout(Duration::from_secs(1), linger(left(server), async {}))
            .await
            .unwrap();
    }
}
