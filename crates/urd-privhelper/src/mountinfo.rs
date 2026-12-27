//! The kernel's table of mounts, `/proc/self/mountinfo`, read strictly.
//!
//! One line per mount: its id, its parent's id, its device `major:minor`, its root within
//! its filesystem, its mount point, its options, optional fields, a `-`, its filesystem's
//! type, its source and the filesystem's options. Space, tab, newline and backslash are
//! written in octal (`\040`, `\011`, `\012`, `\134`) inside the fields.

use std::fmt;

/// One mount.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountEntry {
    /// Its id (`statx`'s `stx_mnt_id`).
    pub mnt_id: u64,
    /// Its parent's id.
    pub parent: u64,
    /// Its filesystem's device (major, minor).
    pub dev: (u32, u32),
    /// Its root, within its filesystem.
    pub root: Vec<u8>,
    /// Where it is mounted, in the reader's view.
    pub mount_point: Vec<u8>,
    /// The mount's own options (`rw,nosuid,nodev,...`).
    pub options: String,
    /// Its filesystem's type (`ext4`, `fuse.urd`, `nfs`).
    pub fstype: String,
    /// Its source.
    pub source: Vec<u8>,
    /// Its filesystem's options.
    pub super_options: Vec<u8>,
}

impl MountEntry {
    /// Whether the mount's own options include `option`.
    pub fn has_option(&self, option: &str) -> bool {
        self.options.split(',').any(|o| o == option)
    }
}

/// Why the table can't be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseError {
    /// The line, from 1.
    pub line: usize,
    /// What is wrong with it.
    pub what: &'static str,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {} of the mount table: {}", self.line, self.what)
    }
}

impl std::error::Error for ParseError {}

/// Reads the whole table.
///
/// # Errors
///
/// The first line that isn't a mount.
pub fn parse(text: &[u8]) -> Result<Vec<MountEntry>, ParseError> {
    let mut mounts = Vec::new();
    for (i, line) in text.split(|&b| b == b'\n').enumerate() {
        if line.is_empty() {
            continue;
        }
        let entry = parse_line(line).map_err(|what| ParseError { line: i + 1, what })?;
        mounts.push(entry);
    }
    Ok(mounts)
}

/// Reads one line.
fn parse_line(line: &[u8]) -> Result<MountEntry, &'static str> {
    let fields: Vec<&[u8]> = line.split(|&b| b == b' ').collect();
    let dash = fields
        .iter()
        .position(|f| *f == b"-")
        .ok_or("no separator")?;
    if dash < 6 {
        return Err("too few fields before the separator");
    }
    let [mnt_id, parent, dev, root, mount_point, options, ..] = fields[..dash] else {
        return Err("too few fields before the separator");
    };
    let [fstype, source, super_options] = fields[dash + 1..] else {
        return Err("not three fields after the separator");
    };
    let colon = dev.iter().position(|&b| b == b':').ok_or("no device")?;
    let (major, minor) = (&dev[..colon], &dev[colon + 1..]);
    Ok(MountEntry {
        mnt_id: number(mnt_id)?,
        parent: number(parent)?,
        dev: (number(major)?, number(minor)?),
        root: unescape(root)?,
        mount_point: unescape(mount_point)?,
        options: text(options)?,
        fstype: text(&unescape(fstype)?)?,
        source: unescape(source)?,
        super_options: unescape(super_options)?,
    })
}

/// A decimal number, digits only.
fn number<T: std::str::FromStr>(field: &[u8]) -> Result<T, &'static str> {
    if field.is_empty() || !field.iter().all(u8::is_ascii_digit) {
        return Err("not a number");
    }
    std::str::from_utf8(field)
        .ok()
        .and_then(|s| s.parse().ok())
        .ok_or("number out of range")
}

/// A field that must be text.
fn text(field: &[u8]) -> Result<String, &'static str> {
    String::from_utf8(field.to_vec()).map_err(|_| "not UTF-8")
}

/// Undoes the octal escapes of a field.
///
/// # Errors
///
/// A backslash not followed by three octal digits of a byte.
pub fn unescape(field: &[u8]) -> Result<Vec<u8>, &'static str> {
    let mut out = Vec::with_capacity(field.len());
    let mut i = 0;
    while let Some(&b) = field.get(i) {
        if b != b'\\' {
            out.push(b);
            i += 1;
            continue;
        }
        let digits = field.get(i + 1..i + 4).ok_or("a cut escape")?;
        let mut value: u32 = 0;
        for &d in digits {
            if !(b'0'..=b'7').contains(&d) {
                return Err("an escape that is not octal");
            }
            value = value * 8 + u32::from(d - b'0');
        }
        out.push(u8::try_from(value).map_err(|_| "an escape beyond a byte")?);
        i += 4;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &[u8] = b"\
22 1 0:21 / /proc rw,nosuid,nodev,noexec,relatime shared:5 - proc proc rw
25 1 259:3 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p3 rw
36 25 0:32 / /home/me/wc rw,nosuid,nodev,relatime shared:1 - fuse.urd urd rw,user_id=1000,group_id=1000,default_permissions
37 25 0:33 / /home/me/my\\040wc\\134x rw - nfs 127.0.0.1:/ rw,vers=3
40 36 259:3 /home/me/cache /home/me/wc/target rw,nosuid,nodev - ext4 /dev/nvme0n1p3 rw
";

    #[test]
    fn reads_every_field() {
        let mounts = parse(SAMPLE).unwrap();
        assert_eq!(mounts.len(), 5);
        let fuse = &mounts[2];
        assert_eq!(fuse.mnt_id, 36);
        assert_eq!(fuse.parent, 25);
        assert_eq!(fuse.dev, (0, 32));
        assert_eq!(fuse.root, b"/");
        assert_eq!(fuse.mount_point, b"/home/me/wc");
        assert!(fuse.has_option("nosuid") && fuse.has_option("nodev"));
        assert!(!fuse.has_option("nosu"));
        assert_eq!(fuse.fstype, "fuse.urd");
        assert_eq!(fuse.source, b"urd");
        assert_eq!(
            fuse.super_options,
            b"rw,user_id=1000,group_id=1000,default_permissions"
        );
        let bind = &mounts[4];
        assert_eq!(bind.root, b"/home/me/cache");
        assert_eq!(bind.parent, 36);
        assert_eq!(mounts[1].dev, (259, 3));
    }

    #[test]
    fn undoes_the_escapes() {
        let mounts = parse(SAMPLE).unwrap();
        assert_eq!(mounts[3].mount_point, b"/home/me/my wc\\x");
        assert_eq!(unescape(b"a\\011b\\012c").unwrap(), b"a\tb\nc");
        assert_eq!(unescape(b"plain").unwrap(), b"plain");
    }

    #[test]
    fn refuses_what_is_not_a_table() {
        for bad in [
            &b"22 1 0:21 / /proc rw shared:5 proc proc rw\n"[..],
            b"x 1 0:21 / /proc rw - proc proc rw\n",
            b"22 1 0-21 / /proc rw - proc proc rw\n",
            b"22 1 0:21 / /proc\n",
            b"22 1 0:21 / /pr\\04 rw - proc proc rw\n",
            b"22 1 0:21 / /pr\\400 rw - proc proc rw\n",
            b"22 1 0:21 / /proc rw - proc\n",
        ] {
            assert!(parse(bad).is_err(), "{:?}", String::from_utf8_lossy(bad));
        }
        assert_eq!(parse(b"").unwrap(), Vec::new());
        let e = parse(b"25 1 259:3 / / rw - ext4 /dev/x rw\nnonsense\n").unwrap_err();
        assert_eq!(e.line, 2);
    }
}
