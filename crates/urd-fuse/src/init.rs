//! The start of a connection: what the filesystem asks for ([`Config`]), what the kernel and
//! the filesystem agree on at INIT ([`Negotiated`]), and the agreement itself
//! ([`negotiate`]).
//!
//! The kernel offers its version and its features; the reply takes the smaller minor version
//! and, of the features the configuration wants, those the kernel offered. This crate speaks
//! every minor version from 7.31 (Linux 5.10) to 7.46. The reply is sized for the kernel's
//! version, its second word of flags (`flags2`) is sent only once both sides agree on
//! `INIT_EXT`, and fields a version doesn't know stay zero.
//!
//! INIT runs once per connection. A connection taken over by another process keeps what was
//! agreed: [`Negotiated::to_bytes`] and [`Negotiated::from_bytes`] carry it across, and the
//! session resumes without a second INIT, which the kernel would never send.

use std::fmt;
use std::num::NonZeroUsize;

use crate::abi::{self, Wire, init_flags as f};

/// The page size the INIT reply counts `max_pages` in. A system with larger pages gets more
/// pages than it needs, which the kernel bounds itself.
const PAGE_SIZE: u32 = 4096;

/// The largest extended attribute's value (`XATTR_SIZE_MAX`), which a SETXATTR carries
/// whole, with its name.
const XATTR_SIZE_MAX: usize = 1 << 16;

/// What the filesystem asks for at INIT, and how many threads serve it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    /// The features wanted ([`abi::init_flags`]); those the kernel doesn't offer are left
    /// out. The default is [`Config::DEFAULT_FLAGS`].
    pub flags: u64,
    /// The largest write the kernel may send, at least 4096; 1 MiB by default. Each worker
    /// reads into a buffer of this size and a page more.
    pub max_write: u32,
    /// The most the kernel may read ahead; the kernel's own bound by default.
    pub max_readahead: u32,
    /// The most background requests (reads ahead, writes back) the kernel keeps pending.
    pub max_background: u16,
    /// The number of pending background requests from which the kernel says it is
    /// congested.
    pub congestion_threshold: u16,
    /// The granularity of the filesystem's times, in nanoseconds.
    pub time_gran: u32,
    /// With [`PASSTHROUGH`](f::PASSTHROUGH): how deep backing files may stack (1 or 2).
    pub max_stack_depth: u32,
    /// Seconds after which the kernel aborts the connection if a request is still not
    /// answered (`REQUEST_TIMEOUT`, from 7.43); 0 for none.
    pub request_timeout: u16,
    /// The worker threads of the session; `None` for the number of CPUs, at most 8.
    pub threads: Option<NonZeroUsize>,
}

impl Config {
    /// The features asked for by default: asynchronous reads, large writes and requests,
    /// parallel lookups and listings, cached symbolic links, the extended SETXATTR, and
    /// the second word of flags.
    pub const DEFAULT_FLAGS: u64 = f::ASYNC_READ
        | f::BIG_WRITES
        | f::PARALLEL_DIROPS
        | f::MAX_PAGES
        | f::CACHE_SYMLINKS
        | f::SETXATTR_EXT
        | f::INIT_EXT;

    /// The default configuration with `flag` asked for as well.
    #[must_use]
    pub const fn with(mut self, flag: u64) -> Config {
        self.flags |= flag;
        self
    }

    /// The configuration without `flag`.
    #[must_use]
    pub const fn without(mut self, flag: u64) -> Config {
        self.flags &= !flag;
        self
    }

    /// The number of worker threads to start.
    pub fn worker_threads(&self) -> usize {
        self.threads.map_or_else(
            || std::thread::available_parallelism().map_or(1, |n| n.get().min(8)),
            NonZeroUsize::get,
        )
    }
}

impl Default for Config {
    fn default() -> Config {
        Config {
            flags: Config::DEFAULT_FLAGS,
            max_write: 1 << 20,
            max_readahead: u32::MAX,
            max_background: 16,
            congestion_threshold: 12,
            time_gran: 1,
            max_stack_depth: 1,
            request_timeout: 0,
            threads: None,
        }
    }
}

/// What the kernel and the filesystem agreed on at INIT: all a session needs to serve the
/// connection, and all a process that takes the connection over needs to go on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Negotiated {
    /// The major version: 7.
    pub major: u32,
    /// The minor version both sides speak.
    pub minor: u32,
    /// The features both sides agreed on ([`abi::init_flags`]).
    pub flags: u64,
    /// The features the kernel offered, which include what it supports without being
    /// asked (such as [`HAS_RESEND`](f::HAS_RESEND) and
    /// [`HAS_EXPIRE_ONLY`](f::HAS_EXPIRE_ONLY)).
    pub offered: u64,
    /// The most the kernel reads ahead.
    pub max_readahead: u32,
    /// The largest write the kernel sends.
    pub max_write: u32,
    /// The largest request in pages, with [`MAX_PAGES`](f::MAX_PAGES).
    pub max_pages: u16,
    /// The most background requests pending.
    pub max_background: u16,
    /// The congestion threshold of background requests.
    pub congestion_threshold: u16,
    /// The granularity of times, in nanoseconds.
    pub time_gran: u32,
    /// How deep backing files may stack, with passthrough; 0 without.
    pub max_stack_depth: u32,
    /// The request timeout in seconds; 0 for none.
    pub request_timeout: u16,
}

/// The version of the bytes of [`Negotiated::to_bytes`].
const NEGOTIATED_VERSION: u8 = 1;
/// Their length.
const NEGOTIATED_LEN: usize = 49;

impl Negotiated {
    /// Whether both sides agreed on `flag`.
    pub const fn has(&self, flag: u64) -> bool {
        self.flags & flag == flag
    }

    /// Whether the kernel offered `flag`.
    pub const fn offers(&self, flag: u64) -> bool {
        self.offered & flag == flag
    }

    /// Whether opens may pass reads and writes through to backing files.
    pub const fn passthrough(&self) -> bool {
        self.has(f::PASSTHROUGH) && self.max_stack_depth > 0
    }

    /// The size of a worker's read buffer: the largest write with a page for its headers,
    /// the largest extended attribute with its name, and never below the kernel's minimum.
    pub fn buffer_size(&self) -> usize {
        let write = usize::try_from(self.max_write).unwrap_or(usize::MAX);
        write
            .max(XATTR_SIZE_MAX)
            .saturating_add(PAGE_SIZE as usize)
            .max(abi::MIN_READ_BUFFER)
    }

    /// The agreement as bytes, for another process to take the connection over.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(NEGOTIATED_LEN);
        out.push(NEGOTIATED_VERSION);
        out.extend_from_slice(&self.major.to_le_bytes());
        out.extend_from_slice(&self.minor.to_le_bytes());
        out.extend_from_slice(&self.flags.to_le_bytes());
        out.extend_from_slice(&self.offered.to_le_bytes());
        out.extend_from_slice(&self.max_readahead.to_le_bytes());
        out.extend_from_slice(&self.max_write.to_le_bytes());
        out.extend_from_slice(&self.max_pages.to_le_bytes());
        out.extend_from_slice(&self.max_background.to_le_bytes());
        out.extend_from_slice(&self.congestion_threshold.to_le_bytes());
        out.extend_from_slice(&self.time_gran.to_le_bytes());
        out.extend_from_slice(&self.max_stack_depth.to_le_bytes());
        out.extend_from_slice(&self.request_timeout.to_le_bytes());
        out
    }

    /// The agreement from the bytes of [`Negotiated::to_bytes`].
    ///
    /// # Errors
    ///
    /// If the bytes are not those of an agreement of this crate's version.
    pub fn from_bytes(bytes: &[u8]) -> Result<Negotiated, DecodeError> {
        let Some((&version, mut rest)) = bytes.split_first() else {
            return Err(DecodeError("no bytes"));
        };
        if version != NEGOTIATED_VERSION {
            return Err(DecodeError("an unknown version"));
        }
        if bytes.len() != NEGOTIATED_LEN {
            return Err(DecodeError("the wrong length"));
        }
        let mut take = |n: usize| {
            let (head, tail) = rest.split_at(n);
            rest = tail;
            head
        };
        let u16_ = |b: &[u8]| u16::from_le_bytes([b[0], b[1]]);
        let u32_ = |b: &[u8]| u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        let u64_ = |b: &[u8]| u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
        let negotiated = Negotiated {
            major: u32_(take(4)),
            minor: u32_(take(4)),
            flags: u64_(take(8)),
            offered: u64_(take(8)),
            max_readahead: u32_(take(4)),
            max_write: u32_(take(4)),
            max_pages: u16_(take(2)),
            max_background: u16_(take(2)),
            congestion_threshold: u16_(take(2)),
            time_gran: u32_(take(4)),
            max_stack_depth: u32_(take(4)),
            request_timeout: u16_(take(2)),
        };
        if negotiated.major != abi::KERNEL_VERSION
            || !(abi::MIN_MINOR_VERSION..=abi::KERNEL_MINOR_VERSION).contains(&negotiated.minor)
        {
            return Err(DecodeError("a version this crate doesn't speak"));
        }
        Ok(negotiated)
    }
}

/// Bytes that are not an agreement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodeError(&'static str);

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the bytes of an INIT agreement have {}", self.0)
    }
}

impl std::error::Error for DecodeError {}

/// How to answer an INIT.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InitAnswer {
    /// Agreed: send the first `size` bytes of `reply`, then serve.
    Agreed {
        /// The reply.
        reply: abi::InitOut,
        /// Its size for the kernel's version.
        size: usize,
        /// What was agreed.
        negotiated: Negotiated,
    },
    /// The kernel speaks a newer major version: send `reply`, which names this crate's
    /// version, and wait for another INIT in it.
    Downgrade {
        /// The reply.
        reply: abi::InitOut,
    },
    /// A version this crate doesn't speak: answer `EPROTO`.
    Refused {
        /// The kernel's major version.
        major: u32,
        /// The kernel's minor version.
        minor: u32,
    },
}

/// Answers the kernel's INIT `init` for the configuration `config`.
pub fn negotiate(init: &abi::InitIn, config: &Config) -> InitAnswer {
    if init.major > abi::KERNEL_VERSION {
        return InitAnswer::Downgrade {
            reply: abi::InitOut {
                major: abi::KERNEL_VERSION,
                minor: abi::KERNEL_MINOR_VERSION,
                ..abi::InitOut::default()
            },
        };
    }
    if init.major < abi::KERNEL_VERSION || init.minor < abi::MIN_MINOR_VERSION {
        return InitAnswer::Refused {
            major: init.major,
            minor: init.minor,
        };
    }
    let minor = init.minor.min(abi::KERNEL_MINOR_VERSION);
    let mut offered = u64::from(init.flags);
    if offered & f::INIT_EXT != 0 {
        offered |= u64::from(init.flags2) << 32;
    }
    let mut wanted = config.flags;
    if config.request_timeout > 0 {
        wanted |= f::REQUEST_TIMEOUT;
    } else {
        wanted &= !f::REQUEST_TIMEOUT;
    }
    let mut flags = wanted & offered;
    // The kernel turns passthrough off with the writeback cache, or with a stack depth it
    // doesn't take: so does the agreement, so that it says what the kernel does.
    if flags & f::WRITEBACK_CACHE != 0 || !(1..=2).contains(&config.max_stack_depth) {
        flags &= !f::PASSTHROUGH;
    }
    // Without INIT_EXT, the high half of the flags can't be sent.
    if flags & f::INIT_EXT == 0 {
        flags &= u64::from(u32::MAX);
    }
    let max_write = config.max_write.max(PAGE_SIZE);
    let max_pages = if flags & f::MAX_PAGES == 0 {
        0
    } else {
        u16::try_from(max_write.div_ceil(PAGE_SIZE)).unwrap_or(u16::MAX)
    };
    let negotiated = Negotiated {
        major: abi::KERNEL_VERSION,
        minor,
        flags,
        offered,
        max_readahead: init.max_readahead.min(config.max_readahead),
        max_write,
        max_pages,
        max_background: config.max_background,
        congestion_threshold: config.congestion_threshold,
        time_gran: config.time_gran,
        max_stack_depth: if flags & f::PASSTHROUGH == 0 {
            0
        } else {
            config.max_stack_depth
        },
        request_timeout: if flags & f::REQUEST_TIMEOUT == 0 {
            0
        } else {
            config.request_timeout
        },
    };
    let (low, high) = split(flags);
    let reply = abi::InitOut {
        major: negotiated.major,
        minor,
        max_readahead: negotiated.max_readahead,
        flags: low,
        max_background: negotiated.max_background,
        congestion_threshold: negotiated.congestion_threshold,
        max_write,
        time_gran: negotiated.time_gran,
        max_pages,
        map_alignment: 0,
        flags2: high,
        max_stack_depth: negotiated.max_stack_depth,
        request_timeout: negotiated.request_timeout,
        unused: [0; 11],
    };
    InitAnswer::Agreed {
        reply,
        size: init_out_size(minor),
        negotiated,
    }
}

/// The two words of the flags: `flags` and `flags2`.
#[allow(
    clippy::cast_possible_truncation,
    reason = "the two halves of the word"
)]
const fn split(flags: u64) -> (u32, u32) {
    (flags as u32, (flags >> 32) as u32)
}

/// The size of the INIT reply a kernel at `7.minor` reads.
pub const fn init_out_size(minor: u32) -> usize {
    if minor < 5 {
        abi::COMPAT_INIT_OUT_SIZE
    } else if minor < 23 {
        abi::COMPAT_22_INIT_OUT_SIZE
    } else {
        abi::InitOut::SIZE
    }
}
