//! Specification of `urd_git::stream`: a stream is read in bounded memory, whatever the size
//! of its data. A blob of 256 MiB, made on the fly and never held whole, is read through a
//! fixed buffer while the bytes the reader holds are counted ([`Reader::held`]).

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::io::{self, BufRead, BufReader, Read};

use urd_git::stream::{Command, Reader};

/// The size of the blob.
const LEN: u64 = 256 << 20;

/// The most the reader may hold: a line of the stream, which are short here.
const BOUND: usize = 4 << 10;

/// A stream made as it is read: a head, then `len` bytes of a pattern, then a tail.
struct Generated {
    head: Vec<u8>,
    at: usize,
    left: u64,
    pattern: Vec<u8>,
    tail: Vec<u8>,
    tail_at: usize,
    step: usize,
}

impl Generated {
    /// A stream of `head`, then `len` bytes of `pattern` over and over, then `tail`.
    fn new(head: &[u8], len: u64, pattern: &[u8], tail: &[u8]) -> Self {
        Self {
            head: head.to_vec(),
            at: 0,
            left: len,
            pattern: pattern.to_vec(),
            tail: tail.to_vec(),
            tail_at: 0,
            step: 0,
        }
    }
}

impl Read for Generated {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.at < self.head.len() {
            let n = buf.len().min(self.head.len() - self.at);
            buf[..n].copy_from_slice(&self.head[self.at..self.at + n]);
            self.at += n;
            return Ok(n);
        }
        if self.left > 0 {
            // The rest of the pattern, as much as fits: a copy, not a loop over bytes, so
            // that an unoptimized test is quick.
            let n = usize::try_from(self.left)
                .unwrap_or(usize::MAX)
                .min(buf.len())
                .min(self.pattern.len() - self.step);
            buf[..n].copy_from_slice(&self.pattern[self.step..self.step + n]);
            self.step = (self.step + n) % self.pattern.len();
            self.left -= n as u64;
            return Ok(n);
        }
        let n = buf.len().min(self.tail.len() - self.tail_at);
        buf[..n].copy_from_slice(&self.tail[self.tail_at..self.tail_at + n]);
        self.tail_at += n;
        Ok(n)
    }
}

/// Reads every command of `input`, each data through a buffer of 64 KiB, checking after each
/// step that the reader holds no more than [`BOUND`]. Gives the bytes of data read and the
/// commands.
fn read_bounded(input: impl BufRead) -> (u64, Vec<Command>, u64) {
    let mut reader = Reader::new(input);
    let mut buffer = vec![0; 64 << 10];
    let mut total = 0;
    let mut commands = Vec::new();
    while let Some(command) = reader.next_command().unwrap() {
        commands.push(command);
        assert!(reader.held() <= BOUND, "{}", reader.held());
        if let Some(mut data) = reader.data() {
            loop {
                let n = data.read(&mut buffer).unwrap();
                if n == 0 {
                    break;
                }
                total += n as u64;
            }
            data.finish().unwrap();
        }
        assert!(reader.held() <= BOUND, "{}", reader.held());
    }
    (total, commands, reader.line())
}

#[test]
fn a_blob_of_256_mib_is_read_in_bounded_memory() {
    // Lines of 1000 bytes, so that the data's line feeds are counted as lines.
    let mut pattern = vec![b'x'; 999];
    pattern.push(b'\n');
    let head = format!("blob\nmark :1\ndata {LEN}\n");
    let stream = Generated::new(head.as_bytes(), LEN, &pattern, b"\ndone\n");
    let (total, commands, line) = read_bounded(BufReader::with_capacity(64 << 10, stream));
    assert_eq!(total, LEN);
    assert_eq!(commands.len(), 2);
    assert_eq!(commands[1], Command::Done);
    // Three lines of commands, the data's lines (its last one is cut), the line feed after
    // it, `done`.
    assert_eq!(line, 3 + LEN / 1000 + 2 + 1);
}

#[test]
fn a_delimited_blob_with_long_lines_is_read_in_bounded_memory() {
    // Lines of 3 MiB, longer than any line the reader takes as a command: a data's lines
    // are never held.
    const DELIMITED: u64 = 64 << 20;
    let mut pattern = vec![b'y'; 3 << 20];
    pattern.push(b'\n');
    let len = DELIMITED / pattern.len() as u64 * pattern.len() as u64;
    let stream = Generated::new(b"blob\ndata <<END\n", len, &pattern, b"END\n\ndone\n");
    let (total, commands, _) = read_bounded(BufReader::with_capacity(64 << 10, stream));
    assert_eq!(total, len);
    assert_eq!(commands.len(), 2);
}

#[test]
fn a_data_left_unread_is_skipped_in_bounded_memory() {
    let head = format!("blob\ndata {LEN}\n");
    let stream = Generated::new(head.as_bytes(), LEN, &vec![b'z'; 64 << 10], b"progress p\n");
    let mut reader = Reader::new(BufReader::new(stream));
    assert!(matches!(
        reader.next_command().unwrap(),
        Some(Command::Blob(_))
    ));
    assert!(matches!(
        reader.next_command().unwrap(),
        Some(Command::Progress(_))
    ));
    assert!(reader.held() <= BOUND);
}
