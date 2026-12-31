//! Bubbles: where the unlanded work of a workspace keeps its objects, apart from the rest,
//! so that dropping it is cheap.

use std::fmt;
use std::str::FromStr;

/// The id of a bubble: 16 bytes, written as 32 lowercase hexadecimal digits.
///
/// The layer above chooses the ids, and never gives one to two bubbles. Written out, an id
/// is safe as the name of a folder on every system and in a key of a metadata store: it
/// holds no `/`, no upper case, and is never `.` nor `..`.
///
/// ```
/// use urd_store::BubbleId;
///
/// let id = BubbleId::from_bytes([0xab; 16]);
/// assert_eq!(id.to_string(), "ab".repeat(16));
/// assert_eq!(id.to_string().parse::<BubbleId>(), Ok(id));
/// assert!("AB".repeat(16).parse::<BubbleId>().is_err());
/// ```
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BubbleId([u8; BubbleId::LEN]);

impl BubbleId {
    /// The length of an id, in bytes.
    pub const LEN: usize = 16;

    /// The id of these bytes.
    pub const fn from_bytes(bytes: [u8; Self::LEN]) -> Self {
        Self(bytes)
    }

    /// The bytes of the id.
    pub const fn as_bytes(&self) -> &[u8; Self::LEN] {
        &self.0
    }
}

/// Why a string is not a [`BubbleId`]: it is not 32 lowercase hexadecimal digits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct InvalidBubbleId;

impl FromStr for BubbleId {
    type Err = InvalidBubbleId;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let digits = text.as_bytes();
        if digits.len() != 2 * Self::LEN {
            return Err(InvalidBubbleId);
        }
        let mut bytes = [0; Self::LEN];
        let (pairs, _) = digits.as_chunks::<2>();
        for (byte, [high, low]) in bytes.iter_mut().zip(pairs) {
            *byte = (digit(*high)? << 4) | digit(*low)?;
        }
        Ok(Self(bytes))
    }
}

/// The value of a lowercase hexadecimal digit.
fn digit(byte: u8) -> Result<u8, InvalidBubbleId> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        _ => Err(InvalidBubbleId),
    }
}

impl fmt::Display for BubbleId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for BubbleId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "BubbleId({self})")
    }
}

impl fmt::Display for InvalidBubbleId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a bubble's id is 32 lowercase hexadecimal digits")
    }
}

impl std::error::Error for InvalidBubbleId {}

/// What the keys of the records of a bubble start with: the bubble's id follows, then `/`
/// ([`bubble_records_prefix`]).
pub const BUBBLE_RECORDS_PREFIX: &[u8] = b"bubble/";

/// What the keys of the records of `bubble` start with: [`BUBBLE_RECORDS_PREFIX`], the
/// bubble's id written out, then `/`.
///
/// Records are in no namespace, but those under this prefix are the facts the work in the
/// bubble set (the derived values of its changesets, the infos of its contents): they stay
/// while the bubble is in the trash, and go with it when it is removed from there
/// ([`ObjectBackend::remove_bubbles`](crate::ObjectBackend::remove_bubbles)). Every id is
/// written with as many digits, so the records of one bubble never start with those of
/// another.
///
/// ```
/// use urd_store::{BubbleId, bubble_records_prefix};
///
/// let prefix = bubble_records_prefix(&BubbleId::from_bytes([1; 16]));
/// assert_eq!(prefix, format!("bubble/{}/", "01".repeat(16)).into_bytes());
/// ```
pub fn bubble_records_prefix(bubble: &BubbleId) -> Vec<u8> {
    [BUBBLE_RECORDS_PREFIX, bubble.to_string().as_bytes(), b"/"].concat()
}
