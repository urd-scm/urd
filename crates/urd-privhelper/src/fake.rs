//! A helper that answers as it is told, for the tests of its callers: a [`Client`] over one
//! end of a socket pair, and a thread on the other that reads each request whole (its
//! descriptors with it) and does what a function of the request says ([`Step`]).
//!
//! It checks nothing and mounts nothing: a test scripts a helper that is present, refuses,
//! is unsupported, or dies in the middle of a request, and looks at the requests it got.

#![allow(
    clippy::disallowed_methods,
    clippy::expect_used,
    reason = "a fake helper for tests: one thread on a socket pair, outside any simulation, \
              which panics if it can't be made"
)]

use std::io::{self, IoSlice, IoSliceMut};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;

use rustix::io::Errno as Raw;
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
};

use crate::client::Client;
use crate::protocol::{MAX_FDS, Request, Response, body_len, frame};

/// What the fake does with a request.
#[derive(Debug)]
pub enum Step {
    /// Answers it with this response, and this descriptor (a `mounted` takes one).
    Answer(Response, Option<OwnedFd>),
    /// Ends the connection without answering: a helper that died.
    Die,
}

impl Step {
    /// Answers `response`, without a descriptor.
    pub fn answer(response: Response) -> Step {
        Step::Answer(response, None)
    }
}

/// A request as the fake got it: the request, and whether a descriptor came with it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Got {
    /// The request.
    pub request: Request,
    /// How many descriptors came with it.
    pub fds: usize,
}

/// The fake helper's side: the requests it got, and its thread.
#[derive(Debug)]
pub struct Fake {
    got: Arc<Mutex<Vec<Got>>>,
    thread: Option<JoinHandle<()>>,
}

impl Fake {
    /// A client, and a fake that answers each request as `answer` says, until the client
    /// goes away or a step is [`Step::Die`].
    ///
    /// # Panics
    ///
    /// If no socket pair or thread can be made.
    pub fn serve(mut answer: impl FnMut(&Request) -> Step + Send + 'static) -> (Client, Fake) {
        let (ours, theirs) = UnixStream::pair().expect("a socket pair");
        let got = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&got);
        let thread = std::thread::Builder::new()
            .name("fake privhelper".to_owned())
            .spawn(move || {
                while let Ok(Some((request, fds))) = read_request(&theirs) {
                    seen.lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(Got {
                            request: request.clone(),
                            fds: fds.len(),
                        });
                    match answer(&request) {
                        Step::Answer(response, fd) => {
                            if send(&theirs, &response, fd.as_ref()).is_err() {
                                break;
                            }
                        }
                        Step::Die => break,
                    }
                }
            })
            .expect("a thread");
        (
            Client::from_stream(ours),
            Fake {
                got,
                thread: Some(thread),
            },
        )
    }

    /// A client, and a fake that takes `steps` in order, one per request, then ends the
    /// connection.
    pub fn scripted(steps: Vec<Step>) -> (Client, Fake) {
        let mut steps = steps.into_iter();
        Fake::serve(move |_| steps.next().unwrap_or(Step::Die))
    }

    /// The requests it got so far.
    pub fn got(&self) -> Vec<Got> {
        self.got
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Waits until the client went away (or a step ended the connection), and gives the
    /// requests it got.
    pub fn finish(mut self) -> Vec<Got> {
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        self.got()
    }
}

/// Reads one request and its descriptors: `None` once the client closed the connection.
fn read_request(stream: &UnixStream) -> io::Result<Option<(Request, Vec<OwnedFd>)>> {
    let mut fds = Vec::new();
    let mut header = [0u8; 4];
    if !fill(stream, &mut header, &mut fds)? {
        return Ok(None);
    }
    let len = body_len(header).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let mut body = vec![0u8; len];
    if !fill(stream, &mut body, &mut fds)? {
        return Ok(None);
    }
    let request =
        Request::decode(&body).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(Some((request, fds)))
}

/// Fills `buf`: false if the connection ended first.
fn fill(stream: &UnixStream, buf: &mut [u8], fds: &mut Vec<OwnedFd>) -> io::Result<bool> {
    let mut done = 0;
    while done < buf.len() {
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS + 1))];
        let mut control = RecvAncillaryBuffer::new(&mut space);
        let rest = buf.get_mut(done..).unwrap_or_default();
        let received = match recvmsg(
            stream,
            &mut [IoSliceMut::new(rest)],
            &mut control,
            RecvFlags::empty(),
        ) {
            Ok(r) => r,
            Err(Raw::INTR) => continue,
            Err(e) => return Err(e.into()),
        };
        for message in control.drain() {
            if let RecvAncillaryMessage::ScmRights(received) = message {
                fds.extend(received);
            }
        }
        if received.bytes == 0 {
            return Ok(false);
        }
        done += received.bytes;
    }
    Ok(true)
}

/// Sends `response`, with `fd` if given.
fn send(stream: &UnixStream, response: &Response, fd: Option<&OwnedFd>) -> io::Result<()> {
    let bytes = frame(&response.encode());
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    let fds: Vec<_> = fd.map(AsFd::as_fd).into_iter().collect();
    if !fds.is_empty() && !control.push(SendAncillaryMessage::ScmRights(&fds)) {
        return Err(io::Error::other("no room for the descriptor"));
    }
    let mut sent = 0;
    while sent < bytes.len() {
        let rest = bytes.get(sent..).unwrap_or_default();
        match sendmsg(
            stream,
            &[IoSlice::new(rest)],
            &mut control,
            SendFlags::empty(),
        ) {
            Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero)),
            Ok(n) => {
                sent += n;
                control = SendAncillaryBuffer::new(&mut []);
            }
            Err(Raw::INTR) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}
