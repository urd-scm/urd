//! Streams of `git fast-import` from untrusted bytes.
//!
//! The reader must never panic, and never hold more than a line of its input, whatever it is
//! given. It must keep the law: a stream it reads to its end, written by the writer, is read
//! back to the same commands, data included.

#![no_main]

use std::io::Read;

use libfuzzer_sys::fuzz_target;
use urd_git::stream::{Command, Reader, Writer};

#[derive(Debug, PartialEq, Eq)]
enum Item {
    Command(Command),
    Data(Vec<u8>, bool),
}

/// The commands and data of `bytes`, if it is read to its end.
fn read(bytes: &[u8]) -> Option<Vec<Item>> {
    let mut reader = Reader::new(bytes);
    let mut items = Vec::new();
    loop {
        // A line is held at most twice over, by the growth of its buffer.
        assert!(
            reader.held() <= 2 * bytes.len() + 64,
            "held {} of {}",
            reader.held(),
            bytes.len()
        );
        let command = reader.next_command().ok()?;
        let Some(command) = command else {
            return Some(items);
        };
        items.push(Item::Command(command));
        if let Some(mut data) = reader.data() {
            let mut read = Vec::new();
            data.read_to_end(&mut read).ok()?;
            let line_feed = data.finish().ok()?;
            items.push(Item::Data(read, line_feed));
        }
    }
}

fuzz_target!(|bytes: &[u8]| {
    let Some(items) = read(bytes) else {
        return;
    };
    let mut writer = Writer::new(Vec::new());
    for item in &items {
        match item {
            Item::Command(command) => writer.command(command),
            Item::Data(data, line_feed) => writer
                .data(data.len() as u64, &mut &data[..])
                .and_then(|()| if *line_feed { writer.line_feed() } else { Ok(()) }),
        }
        .expect("what is read is written");
    }
    let written = writer.finish().expect("what is read is written");
    assert_eq!(
        read(&written).as_ref(),
        Some(&items),
        "not read back the same: {}",
        written.escape_ascii()
    );
});
