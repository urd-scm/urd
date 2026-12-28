//! The frames a pool and its workers exchange over the worker's two pipes.
//!
//! Each frame is its length, 4 bytes little-endian, then that many bytes: its body. A
//! reader knows the largest body it takes before it allocates ([`read_frame`]), so a length
//! past it is an error, not a large allocation. Integers are little-endian.
//!
//! # The hello
//!
//! A worker writes one frame as soon as it has locked itself down, before it reads a
//! request: [`HELLO`], then a byte, 0 if it is ready; else the step of its lock-down that
//! failed (1: closing its descriptors, 2: the limits of its resources, 3: the filter of
//! system calls) and the error number of the system, 4 bytes.
//!
//! # A request
//!
//! | Bytes | What |
//! |---|---|
//! | 1 | 1: a merge |
//! | 1 | `n`, the length of the language's name, 1 to [`MAX_NAME`] |
//! | `n` | the language's name, as [`Language::name`] writes it |
//! | 4 | [`Limits::max_bytes`], at most [`MAX_INPUT`] |
//! | 8 | [`Limits::max_work`] |
//! | 2 | [`Limits::max_unparsed`] |
//! | 4 + `b` | the base: its length, at most [`MAX_INPUT`], then its bytes |
//! | 4 + `o` | ours, the same way |
//! | 4 + `t` | theirs, the same way |
//!
//! # An answer
//!
//! | Bytes | What |
//! |---|---|
//! | 1 | 0: clean, and the rest of the body is the merged file, at most [`MAX_CLEAN`] bytes |
//! | 1 | 1: conflicts, and nothing follows |
//! | 1 + 1 + … | 2: not handled, then the reason: 0 language unknown, 1 language not built (then its name: 1 byte of length, then the name), 2 too large, 3 too much work, 4 an input that doesn't parse (then the side: 0 base, 1 ours, 2 theirs), 5 a result that wouldn't parse, 6 a change lost, 7 no separator, 8 the grammar refused |
//!
//! The decoders are strict: a byte too many or too few, a length past its bound, a code
//! no frame has, a name that names no language, are each an error. So a value has one
//! encoding, and the decoders are what a fuzzer can check: whatever decodes encodes again
//! to the same bytes.

use std::io;

use crate::{Language, Limits, NotHandled, Side};

/// The largest base, ours or theirs a request carries: the default limit of a merge.
pub const MAX_INPUT: usize = 4 << 20;

/// The largest merged file a clean answer carries.
pub const MAX_CLEAN: usize = 12 << 20;

/// The longest name of a language in a frame.
pub const MAX_NAME: usize = 64;

/// The largest body of a request.
pub const MAX_REQUEST: usize = 1 + 1 + MAX_NAME + 4 + 8 + 2 + 3 * (4 + MAX_INPUT);

/// The largest body of an answer.
pub const MAX_ANSWER: usize = 1 + MAX_CLEAN;

/// The largest body of a hello.
pub const MAX_HELLO: usize = HELLO.len() + 1 + 4;

/// What a hello starts with: the worker's protocol and its version.
pub const HELLO: [u8; 8] = *b"urd-sx01";

/// The kind of a merge request.
const MERGE: u8 = 1;

/// The kind of a request that tests the sandbox.
#[cfg(feature = "sandbox-test")]
const PROBE: u8 = 0xf0;

/// The codes of answers.
const CLEAN: u8 = 0;
const CONFLICTS: u8 = 1;
const NOT_HANDLED: u8 = 2;
#[cfg(feature = "sandbox-test")]
const PROBED: u8 = 0xf0;

/// Why a frame does not decode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum FrameError {
    /// The body ends before its last field.
    Truncated,
    /// Bytes follow the last field.
    Trailing,
    /// A length or a limit is past its bound.
    TooLarge,
    /// A code no frame has: a kind of request, of answer, a reason, a side, a step.
    UnknownCode,
    /// A name that names no language.
    UnknownLanguage,
    /// A hello that doesn't start with [`HELLO`]: another program, or another version.
    NotHello,
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Truncated => "the frame ends too soon",
            Self::Trailing => "bytes follow the end of the frame",
            Self::TooLarge => "a length in the frame is past its bound",
            Self::UnknownCode => "the frame holds a code no frame has",
            Self::UnknownLanguage => "the frame names no language",
            Self::NotHello => "not the hello of a syntax worker of this version",
        })
    }
}

impl std::error::Error for FrameError {}

/// A merge to make: the three versions of a file, as source files in a language, within
/// limits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MergeRequest<'a> {
    /// The language.
    pub language: Language,
    /// The bounds of the merge; [`Limits::max_bytes`] at most [`MAX_INPUT`].
    pub limits: Limits,
    /// The common ancestor.
    pub base: &'a [u8],
    /// Our side.
    pub ours: &'a [u8],
    /// Their side.
    pub theirs: &'a [u8],
}

/// What a pool asks of a worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Request<'a> {
    /// A merge.
    Merge(MergeRequest<'a>),
    /// A test of the sandbox: see [`Probe`].
    #[cfg(feature = "sandbox-test")]
    Probe(Probe),
}

/// What a worker answers to a merge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Reply<'a> {
    /// The merged file.
    Clean(&'a [u8]),
    /// The merge leaves conflicts.
    Conflicts,
    /// The merge is not for the syntax step.
    NotHandled(NotHandled),
    /// The answer to a test of the sandbox that answers.
    #[cfg(feature = "sandbox-test")]
    Probed(u64),
}

/// A worker's first frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Hello {
    /// It locked itself down and waits for requests.
    Ready,
    /// A step of its lock-down failed, with the error number the system gave.
    Failed {
        /// The step.
        step: SetupStep,
        /// The error number.
        errno: i32,
    },
}

/// A step of a worker's lock-down.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SetupStep {
    /// Closing every descriptor but its two pipes.
    Descriptors,
    /// Setting the limits of its resources.
    Limits,
    /// Setting its filter of system calls.
    Filter,
}

impl std::fmt::Display for SetupStep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Descriptors => "closing its descriptors",
            Self::Limits => "setting the limits of its resources",
            Self::Filter => "setting its filter of system calls",
        })
    }
}

/// A request that tests the sandbox: what a worker that a crafted file took over could
/// try. Only in builds with the feature `sandbox-test`.
#[cfg(feature = "sandbox-test")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Probe {
    /// Answers 42: the worker serves.
    Echo,
    /// Opens a file.
    Open,
    /// Makes a socket.
    Socket,
    /// Runs another program in its place (`execve`).
    Exec,
    /// Starts another program beside it.
    Spawn,
    /// Maps memory that can run code.
    MapExecutable,
    /// Writes on its standard error, a descriptor it may not write.
    WriteError,
    /// Reads its standard output, a descriptor it may not read.
    ReadOutput,
    /// Computes forever.
    Spin,
    /// Takes this many bytes of memory, and dies if it can't.
    Allocate(u64),
    /// Tries to take this many bytes of memory: answers 1 if it could, 0 if not.
    TryAllocate(u64),
    /// Ends without answering.
    Exit,
    /// Writes half an answer, then ends.
    HalfAnswer,
    /// Answers a frame that doesn't decode.
    Garbage,
}

#[cfg(feature = "sandbox-test")]
impl Probe {
    fn code(self) -> (u8, u64) {
        match self {
            Self::Echo => (0, 0),
            Self::Open => (1, 0),
            Self::Socket => (2, 0),
            Self::Exec => (3, 0),
            Self::Spawn => (4, 0),
            Self::MapExecutable => (5, 0),
            Self::WriteError => (6, 0),
            Self::ReadOutput => (7, 0),
            Self::Spin => (8, 0),
            Self::Allocate(bytes) => (9, bytes),
            Self::TryAllocate(bytes) => (10, bytes),
            Self::Exit => (11, 0),
            Self::HalfAnswer => (12, 0),
            Self::Garbage => (13, 0),
        }
    }

    fn from_code(code: u8, value: u64) -> Result<Self, FrameError> {
        let probe = match code {
            0 => Self::Echo,
            1 => Self::Open,
            2 => Self::Socket,
            3 => Self::Exec,
            4 => Self::Spawn,
            5 => Self::MapExecutable,
            6 => Self::WriteError,
            7 => Self::ReadOutput,
            8 => Self::Spin,
            9 => return Ok(Self::Allocate(value)),
            10 => return Ok(Self::TryAllocate(value)),
            11 => Self::Exit,
            12 => Self::HalfAnswer,
            13 => Self::Garbage,
            _ => return Err(FrameError::UnknownCode),
        };
        if value == 0 {
            Ok(probe)
        } else {
            Err(FrameError::UnknownCode)
        }
    }
}

/// A frame being written: its length is filled in at the end.
struct Frame(Vec<u8>);

impl Frame {
    fn new(capacity: usize) -> Self {
        let mut bytes = Vec::with_capacity(4 + capacity);
        bytes.extend_from_slice(&[0; 4]);
        Self(bytes)
    }

    fn byte(&mut self, byte: u8) {
        self.0.push(byte);
    }

    fn bytes(&mut self, bytes: &[u8]) {
        self.0.extend_from_slice(bytes);
    }

    /// A length or a value that fits 4 bytes by the bounds of the frame.
    fn u32(&mut self, value: usize) {
        self.bytes(&u32::try_from(value).unwrap_or(u32::MAX).to_le_bytes());
    }

    fn sized(&mut self, bytes: &[u8]) {
        self.u32(bytes.len());
        self.bytes(bytes);
    }

    fn name(&mut self, name: &str) {
        self.byte(u8::try_from(name.len()).unwrap_or(u8::MAX));
        self.bytes(name.as_bytes());
    }

    fn finish(mut self) -> Vec<u8> {
        let length = u32::try_from(self.0.len() - 4).unwrap_or(u32::MAX);
        self.0[..4].copy_from_slice(&length.to_le_bytes());
        self.0
    }
}

/// A body being read, field by field.
struct Fields<'a>(&'a [u8]);

impl<'a> Fields<'a> {
    fn take(&mut self, length: usize) -> Result<&'a [u8], FrameError> {
        if self.0.len() < length {
            return Err(FrameError::Truncated);
        }
        let (taken, rest) = self.0.split_at(length);
        self.0 = rest;
        Ok(taken)
    }

    fn byte(&mut self) -> Result<u8, FrameError> {
        Ok(self.take(1)?[0])
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], FrameError> {
        let mut array = [0; N];
        array.copy_from_slice(self.take(N)?);
        Ok(array)
    }

    fn u16(&mut self) -> Result<u16, FrameError> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    fn u32(&mut self) -> Result<u32, FrameError> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    fn u64(&mut self) -> Result<u64, FrameError> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    /// A length at most `bound`.
    fn length(&mut self, bound: usize) -> Result<usize, FrameError> {
        let length = usize::try_from(self.u32()?).map_err(|_| FrameError::TooLarge)?;
        if length > bound {
            return Err(FrameError::TooLarge);
        }
        Ok(length)
    }

    fn sized(&mut self, bound: usize) -> Result<&'a [u8], FrameError> {
        let length = self.length(bound)?;
        self.take(length)
    }

    fn language(&mut self) -> Result<Language, FrameError> {
        let length = usize::from(self.byte()?);
        if length == 0 || length > MAX_NAME {
            return Err(FrameError::TooLarge);
        }
        let name = self.take(length)?;
        Language::ALL
            .iter()
            .copied()
            .find(|language| language.name().as_bytes() == name)
            .ok_or(FrameError::UnknownLanguage)
    }

    fn rest(self) -> &'a [u8] {
        self.0
    }

    fn end(self) -> Result<(), FrameError> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(FrameError::Trailing)
        }
    }
}

/// The frame of a request, its length first.
///
/// The bounds are the caller's to keep: a request whose inputs or limits are past them
/// encodes, but no worker takes it.
pub fn encode_request(request: &Request<'_>) -> Vec<u8> {
    match request {
        Request::Merge(merge) => {
            let size = merge.base.len() + merge.ours.len() + merge.theirs.len();
            let mut frame = Frame::new(32 + size);
            frame.byte(MERGE);
            frame.name(merge.language.name());
            frame.u32(merge.limits.max_bytes);
            frame.bytes(&merge.limits.max_work.to_le_bytes());
            frame.bytes(&merge.limits.max_unparsed.to_le_bytes());
            frame.sized(merge.base);
            frame.sized(merge.ours);
            frame.sized(merge.theirs);
            frame.finish()
        }
        #[cfg(feature = "sandbox-test")]
        Request::Probe(probe) => {
            let (code, value) = probe.code();
            let mut frame = Frame::new(10);
            frame.byte(PROBE);
            frame.byte(code);
            frame.bytes(&value.to_le_bytes());
            frame.finish()
        }
    }
}

/// The request whose body is `body`.
///
/// # Errors
///
/// A [`FrameError`] if `body` is not the body of a request, exactly.
pub fn decode_request(body: &[u8]) -> Result<Request<'_>, FrameError> {
    let mut fields = Fields(body);
    match fields.byte()? {
        MERGE => {
            let language = fields.language()?;
            let max_bytes = fields.length(MAX_INPUT)?;
            let max_work = fields.u64()?;
            let max_unparsed = fields.u16()?;
            let base = fields.sized(MAX_INPUT)?;
            let ours = fields.sized(MAX_INPUT)?;
            let theirs = fields.sized(MAX_INPUT)?;
            fields.end()?;
            Ok(Request::Merge(MergeRequest {
                language,
                limits: Limits {
                    max_bytes,
                    max_work,
                    max_unparsed,
                },
                base,
                ours,
                theirs,
            }))
        }
        #[cfg(feature = "sandbox-test")]
        PROBE => {
            let code = fields.byte()?;
            let value = fields.u64()?;
            fields.end()?;
            Ok(Request::Probe(Probe::from_code(code, value)?))
        }
        _ => Err(FrameError::UnknownCode),
    }
}

/// The frame of an answer, its length first.
pub fn encode_reply(reply: &Reply<'_>) -> Vec<u8> {
    match reply {
        Reply::Clean(merged) => {
            let mut frame = Frame::new(1 + merged.len());
            frame.byte(CLEAN);
            frame.bytes(merged);
            frame.finish()
        }
        Reply::Conflicts => {
            let mut frame = Frame::new(1);
            frame.byte(CONFLICTS);
            frame.finish()
        }
        Reply::NotHandled(why) => {
            let mut frame = Frame::new(2 + 1 + MAX_NAME);
            frame.byte(NOT_HANDLED);
            match why {
                NotHandled::UnknownLanguage => frame.byte(0),
                NotHandled::LanguageNotBuilt(language) => {
                    frame.byte(1);
                    frame.name(language.name());
                }
                NotHandled::TooLarge => frame.byte(2),
                NotHandled::TooMuchWork => frame.byte(3),
                NotHandled::Unparsable(side) => {
                    frame.byte(4);
                    frame.byte(match side {
                        Side::Base => 0,
                        Side::Ours => 1,
                        Side::Theirs => 2,
                    });
                }
                NotHandled::ResultUnparsable => frame.byte(5),
                NotHandled::ChangeLost => frame.byte(6),
                NotHandled::NoSeparator => frame.byte(7),
                NotHandled::GrammarRefused => frame.byte(8),
            }
            frame.finish()
        }
        #[cfg(feature = "sandbox-test")]
        Reply::Probed(value) => {
            let mut frame = Frame::new(9);
            frame.byte(PROBED);
            frame.bytes(&value.to_le_bytes());
            frame.finish()
        }
    }
}

/// The answer whose body is `body`.
///
/// # Errors
///
/// A [`FrameError`] if `body` is not the body of an answer, exactly.
pub fn decode_reply(body: &[u8]) -> Result<Reply<'_>, FrameError> {
    let mut fields = Fields(body);
    match fields.byte()? {
        CLEAN => {
            let merged = fields.rest();
            if merged.len() > MAX_CLEAN {
                return Err(FrameError::TooLarge);
            }
            Ok(Reply::Clean(merged))
        }
        CONFLICTS => {
            fields.end()?;
            Ok(Reply::Conflicts)
        }
        NOT_HANDLED => {
            let why = match fields.byte()? {
                0 => NotHandled::UnknownLanguage,
                1 => NotHandled::LanguageNotBuilt(fields.language()?),
                2 => NotHandled::TooLarge,
                3 => NotHandled::TooMuchWork,
                4 => NotHandled::Unparsable(match fields.byte()? {
                    0 => Side::Base,
                    1 => Side::Ours,
                    2 => Side::Theirs,
                    _ => return Err(FrameError::UnknownCode),
                }),
                5 => NotHandled::ResultUnparsable,
                6 => NotHandled::ChangeLost,
                7 => NotHandled::NoSeparator,
                8 => NotHandled::GrammarRefused,
                _ => return Err(FrameError::UnknownCode),
            };
            fields.end()?;
            Ok(Reply::NotHandled(why))
        }
        #[cfg(feature = "sandbox-test")]
        PROBED => {
            let value = fields.u64()?;
            fields.end()?;
            Ok(Reply::Probed(value))
        }
        _ => Err(FrameError::UnknownCode),
    }
}

/// The frame of a hello, its length first.
pub fn encode_hello(hello: Hello) -> Vec<u8> {
    let mut frame = Frame::new(MAX_HELLO);
    frame.bytes(&HELLO);
    match hello {
        Hello::Ready => frame.byte(0),
        Hello::Failed { step, errno } => {
            frame.byte(match step {
                SetupStep::Descriptors => 1,
                SetupStep::Limits => 2,
                SetupStep::Filter => 3,
            });
            frame.bytes(&errno.to_le_bytes());
        }
    }
    frame.finish()
}

/// The hello whose body is `body`.
///
/// # Errors
///
/// [`FrameError::NotHello`] if `body` doesn't start with [`HELLO`]; another
/// [`FrameError`] if it is not the body of a hello, exactly.
pub fn decode_hello(body: &[u8]) -> Result<Hello, FrameError> {
    let mut fields = Fields(body);
    if fields.take(HELLO.len()).map_err(|_| FrameError::NotHello)? != HELLO {
        return Err(FrameError::NotHello);
    }
    let step = match fields.byte()? {
        0 => {
            fields.end()?;
            return Ok(Hello::Ready);
        }
        1 => SetupStep::Descriptors,
        2 => SetupStep::Limits,
        3 => SetupStep::Filter,
        _ => return Err(FrameError::UnknownCode),
    };
    let errno = i32::from_le_bytes(fields.array()?);
    fields.end()?;
    Ok(Hello::Failed { step, errno })
}

/// Reads one frame and gives its body; `None` at the end of the stream, before a frame.
///
/// # Errors
///
/// [`io::ErrorKind::InvalidData`] if the frame's length is past `max`, before anything of
/// its body is read or allocated; [`io::ErrorKind::UnexpectedEof`] if the stream ends in a
/// frame; the errors of `reader`.
pub fn read_frame(reader: &mut impl io::Read, max: usize) -> io::Result<Option<Vec<u8>>> {
    let mut length = [0; 4];
    let mut got = 0;
    while got < length.len() {
        match reader.read(&mut length[got..]) {
            Ok(0) if got == 0 => return Ok(None),
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(read) => got += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    let length = usize::try_from(u32::from_le_bytes(length)).unwrap_or(usize::MAX);
    if length > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            FrameError::TooLarge,
        ));
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    Ok(Some(body))
}

#[cfg(test)]
mod tests;
