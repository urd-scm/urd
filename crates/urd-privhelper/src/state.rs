//! The mounts the helper made, as it remembers them, and the state file that keeps them
//! across restarts (in `/run/urd-privhelper/`, which the system empties at boot, when the
//! mounts are gone too).
//!
//! A record names its mount by what the kernel's table says of it: its id, its device, its
//! type and its mount point. A record is live while the table holds a mount with all four;
//! one that isn't is forgotten, so that a mount id the kernel gives again to another mount
//! never names it.
//!
//! The file holds one line per record: `1 <uid> <kind> <mnt_id> <parent> <major>:<minor>
//! <type> <mount point in hexadecimal>`. A file with a line that doesn't read is ignored
//! whole.

use std::fmt;

use crate::mountinfo::MountEntry;

/// What the helper mounted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    /// A FUSE mount.
    Fuse,
    /// An NFS mount.
    Nfs,
    /// A bind inside one of the others.
    Bind,
}

impl Kind {
    /// The kind's name in the state file and the log.
    pub const fn name(self) -> &'static str {
        match self {
            Kind::Fuse => "fuse",
            Kind::Nfs => "nfs",
            Kind::Bind => "bind",
        }
    }
}

/// A mount the helper made, for whom.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    /// The user it was made for.
    pub uid: u32,
    /// What it is.
    pub kind: Kind,
    /// Its id.
    pub mnt_id: u64,
    /// Its parent's id: for a bind, the helper's mount it lies in.
    pub parent: u64,
    /// Its filesystem's device.
    pub dev: (u32, u32),
    /// Its filesystem's type.
    pub fstype: String,
    /// Where it is mounted.
    pub mount_point: Vec<u8>,
}

impl Record {
    /// Whether `mounts` still holds this mount.
    pub fn is_live(&self, mounts: &[MountEntry]) -> bool {
        mounts.iter().any(|m| {
            m.mnt_id == self.mnt_id
                && m.dev == self.dev
                && m.fstype == self.fstype
                && m.mount_point == self.mount_point
        })
    }
}

/// Why a state file doesn't read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StateError {
    /// The line, from 1.
    pub line: usize,
}

impl fmt::Display for StateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {} of the state file doesn't read", self.line)
    }
}

impl std::error::Error for StateError {}

/// The state file of `records`.
pub fn encode(records: &[Record]) -> Vec<u8> {
    use std::fmt::Write as _;
    let mut out = String::new();
    for r in records {
        let _ = write!(
            out,
            "1 {} {} {} {} {}:{} {} ",
            r.uid,
            r.kind.name(),
            r.mnt_id,
            r.parent,
            r.dev.0,
            r.dev.1,
            r.fstype
        );
        for b in &r.mount_point {
            let _ = write!(out, "{b:02x}");
        }
        out.push('\n');
    }
    out.into_bytes()
}

/// The records of a state file.
///
/// # Errors
///
/// The first line that doesn't read.
pub fn decode(bytes: &[u8]) -> Result<Vec<Record>, StateError> {
    let text = std::str::from_utf8(bytes).map_err(|_| StateError { line: 1 })?;
    let mut records = Vec::new();
    let mut rest = text;
    let mut line = 0;
    while !rest.is_empty() {
        line += 1;
        // Every line ends with a newline, the last one too.
        let (one, after) = rest.split_once('\n').ok_or(StateError { line })?;
        records.push(decode_line(one).ok_or(StateError { line })?);
        rest = after;
    }
    Ok(records)
}

/// Reads one line.
fn decode_line(line: &str) -> Option<Record> {
    let mut fields = line.split(' ');
    let mut next = || fields.next();
    if next()? != "1" {
        return None;
    }
    let uid = digits(next()?)?;
    let kind = match next()? {
        "fuse" => Kind::Fuse,
        "nfs" => Kind::Nfs,
        "bind" => Kind::Bind,
        _ => return None,
    };
    let mnt_id = digits(next()?)?;
    let parent = digits(next()?)?;
    let (major, minor) = next()?.split_once(':')?;
    let dev = (digits(major)?, digits(minor)?);
    let fstype = next()?;
    if fstype.is_empty()
        || !fstype
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return None;
    }
    let hex = next()?.as_bytes();
    if next().is_some() || hex.len() % 2 != 0 {
        return None;
    }
    let mount_point = hex
        .chunks(2)
        .map(|pair| {
            let s = std::str::from_utf8(pair).ok()?;
            if !s.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            u8::from_str_radix(s, 16).ok()
        })
        .collect::<Option<Vec<u8>>>()?;
    Some(Record {
        uid,
        kind,
        mnt_id,
        parent,
        dev,
        fstype: fstype.to_owned(),
        mount_point,
    })
}

/// A decimal number, digits only.
fn digits<T: std::str::FromStr>(s: &str) -> Option<T> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(kind: Kind, mount_point: &[u8]) -> Record {
        Record {
            uid: 1000,
            kind,
            mnt_id: 36,
            parent: 25,
            dev: (0, 32),
            fstype: "fuse.urd".to_owned(),
            mount_point: mount_point.to_vec(),
        }
    }

    fn entry(mnt_id: u64, dev: (u32, u32), fstype: &str, mount_point: &[u8]) -> MountEntry {
        MountEntry {
            mnt_id,
            parent: 25,
            dev,
            root: b"/".to_vec(),
            mount_point: mount_point.to_vec(),
            options: "rw".to_owned(),
            fstype: fstype.to_owned(),
            source: b"urd".to_vec(),
            super_options: b"rw".to_vec(),
        }
    }

    #[test]
    fn records_come_back_from_their_file() {
        let records = vec![
            record(Kind::Fuse, b"/home/me/wc"),
            record(Kind::Nfs, b"/home/me/odd name\nwith\\ all"),
            Record {
                uid: u32::MAX,
                kind: Kind::Bind,
                mnt_id: u64::MAX,
                parent: 36,
                dev: (259, 3),
                fstype: "ext4".to_owned(),
                mount_point: vec![0xff, b'/', 0x80],
            },
        ];
        let bytes = encode(&records);
        assert_eq!(decode(&bytes).unwrap(), records);
        assert_eq!(decode(b"").unwrap(), Vec::new());
        assert_eq!(encode(&[]), b"");
    }

    #[test]
    fn a_line_that_does_not_read_spoils_the_file() {
        let good = encode(&[record(Kind::Fuse, b"/a")]);
        let good = String::from_utf8(good).unwrap();
        for bad in [
            format!("{good}2 1000 fuse 36 25 0:32 fuse.urd 2f61\n"),
            format!("{good}1 1000 mount 36 25 0:32 fuse.urd 2f61\n"),
            format!("{good}1 x fuse 36 25 0:32 fuse.urd 2f61\n"),
            format!("{good}1 1000 fuse 36 25 0-32 fuse.urd 2f61\n"),
            format!("{good}1 1000 fuse 36 25 0:32 fuse.urd 2f6\n"),
            format!("{good}1 1000 fuse 36 25 0:32 fuse.urd 2g61\n"),
            format!("{good}1 1000 fuse 36 25 0:32 fu se 2f61\n"),
            format!("{good}1 1000 fuse 36 25 0:32 fuse.urd 2f61 extra\n"),
            format!("{good}1 1000 fuse 36 25 0:32 fuse.urd\n"),
            format!("{good}1 1000 fuse 36 25 0:32 fuse.urd 2f61"),
        ] {
            let e = decode(bad.as_bytes()).unwrap_err();
            assert_eq!(e.line, 2, "{bad:?}");
        }
    }

    #[test]
    fn a_record_lives_while_the_table_holds_its_mount() {
        let r = record(Kind::Fuse, b"/home/me/wc");
        let live = entry(36, (0, 32), "fuse.urd", b"/home/me/wc");
        assert!(r.is_live(std::slice::from_ref(&live)));
        assert!(!r.is_live(&[]));
        // The id given again to another mount, by device, type or place.
        assert!(!r.is_live(&[entry(36, (0, 33), "fuse.urd", b"/home/me/wc")]));
        assert!(!r.is_live(&[entry(36, (0, 32), "fuse.other", b"/home/me/wc")]));
        assert!(!r.is_live(&[entry(36, (0, 32), "fuse.urd", b"/home/you/wc")]));
        assert!(!r.is_live(&[entry(37, (0, 32), "fuse.urd", b"/home/me/wc")]));
    }
}
