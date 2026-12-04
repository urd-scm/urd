//! Segment files: their names and their header.
//!
//! A segment is named by its number, as 16 lower-case hexadecimal digits and `.seg`
//! (`0000000000000001.seg`), so that the sorted listing of the store's directory is the
//! order of its segments. Only that exact form names a segment: a name that differs only by
//! the case of a letter would be the same file on some systems and another on others.
//!
//! ```text
//! segment := header (16) ‖ frame*
//! header  := "URDSEG" ‖ 0x00 ‖ layout version 0x01 ‖ number (u64, little-endian)
//! ```
//!
//! The frames are those of [`urd_types::frame`]. The header repeats the number of the file's
//! name, so that a file renamed by mistake shows.

use std::ffi::OsStr;

/// The length of a segment's header.
pub const HEADER_LEN: usize = 16;

/// The first 8 bytes of every segment: `URDSEG`, a zero byte, then the layout version.
pub const MAGIC: [u8; 8] = *b"URDSEG\x00\x01";

/// The layout of segments this version writes and reads: the last byte of [`MAGIC`].
pub const LAYOUT_VERSION: u8 = MAGIC[7];

/// The extension of a segment file's name.
const EXTENSION: &str = ".seg";

/// The number of hexadecimal digits in a segment file's name.
const DIGITS: usize = 16;

/// The header of the segment numbered `number`.
pub fn header(number: u64) -> [u8; HEADER_LEN] {
    let mut header = [0; HEADER_LEN];
    header[..MAGIC.len()].copy_from_slice(&MAGIC);
    header[MAGIC.len()..].copy_from_slice(&number.to_le_bytes());
    header
}

/// The name of the file of the segment numbered `number`.
pub fn file_name(number: u64) -> String {
    format!("{number:016x}{EXTENSION}")
}

/// The number of the segment whose file is named `name`, if `name` is exactly the name
/// [`file_name`] gives it.
pub fn parse_file_name(name: &OsStr) -> Option<u64> {
    let digits = name.to_str()?.strip_suffix(EXTENSION)?;
    let lower_hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
    if digits.len() != DIGITS || !digits.bytes().all(lower_hex) {
        return None;
    }
    u64::from_str_radix(digits, 16).ok()
}
