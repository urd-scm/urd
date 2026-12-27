//! The kernel's tables of TCP sockets, `/proc/net/tcp` and `/proc/net/tcp6`, for the
//! sockets that listen on a port and their owners.
//!
//! Each line after the header: a slot, the local address and port in hexadecimal (the
//! address as the bytes of its integers in the host's order), the remote one, the state
//! (`0A` is listening), queues, timers, retransmits, then the owner's uid.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use crate::policy::Listener;

/// The state of a listening socket.
const LISTEN: u8 = 0x0a;

/// A socket of the table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Socket {
    /// Its local address.
    pub addr: IpAddr,
    /// Its local port.
    pub port: u16,
    /// Its state.
    pub state: u8,
    /// Its owner.
    pub uid: u32,
}

/// Reads a table: IPv6 addresses if `v6`.
///
/// # Errors
///
/// The line, from 1, that isn't a socket.
pub fn parse(text: &[u8], v6: bool) -> Result<Vec<Socket>, usize> {
    let mut sockets = Vec::new();
    // The first line is the header.
    for (i, line) in text.split(|&b| b == b'\n').enumerate().skip(1) {
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        sockets.push(parse_line(line, v6).ok_or(i + 1)?);
    }
    Ok(sockets)
}

/// Reads one line.
fn parse_line(line: &[u8], v6: bool) -> Option<Socket> {
    let line = std::str::from_utf8(line).ok()?;
    let fields: Vec<&str> = line.split_ascii_whitespace().collect();
    let [
        slot,
        local,
        _remote,
        state,
        _queues,
        _timer,
        _retransmits,
        uid,
        ..,
    ] = fields[..]
    else {
        return None;
    };
    if !slot.ends_with(':') {
        return None;
    }
    let (addr, port) = local.split_once(':')?;
    let addr = if v6 {
        if addr.len() != 32 {
            return None;
        }
        let mut bytes = [0u8; 16];
        for (i, chunk) in bytes.chunks_mut(4).enumerate() {
            let word = hex_u32(addr.get(i * 8..i * 8 + 8)?)?;
            chunk.copy_from_slice(&word.to_ne_bytes());
        }
        IpAddr::from(Ipv6Addr::from(bytes))
    } else {
        if addr.len() != 8 {
            return None;
        }
        IpAddr::from(Ipv4Addr::from(hex_u32(addr)?.to_ne_bytes()))
    };
    if port.len() != 4 || state.len() != 2 {
        return None;
    }
    let port = u16::try_from(hex_u32(port)?).ok()?;
    let state = u8::try_from(hex_u32(state)?).ok()?;
    if uid.is_empty() || !uid.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(Socket {
        addr,
        port,
        state,
        uid: uid.parse().ok()?,
    })
}

/// A hexadecimal number, digits only.
fn hex_u32(s: &str) -> Option<u32> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(s, 16).ok()
}

/// The sockets of `sockets` that listen on `port`.
pub fn listeners(sockets: &[Socket], port: u16) -> Vec<Listener> {
    sockets
        .iter()
        .filter(|s| s.port == port && s.state == LISTEN)
        .map(|s| Listener {
            loopback: takes_loopback(s.addr),
            uid: s.uid,
        })
        .collect()
}

/// Whether a socket bound to `addr` takes connections to 127.0.0.1.
fn takes_loopback(addr: IpAddr) -> bool {
    match addr {
        IpAddr::V4(a) => a == Ipv4Addr::LOCALHOST || a.is_unspecified(),
        // Every address of IPv6 takes IPv4's too, unless the socket is IPv6 only, which the
        // table doesn't say: counted as taking them.
        IpAddr::V6(a) => a.is_unspecified() || a.to_ipv4_mapped() == Some(Ipv4Addr::LOCALHOST),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TCP: &[u8] = b"  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 41234 1 0000000000000000 100 0 0 10 0
   1: 00000000:0016 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 1234 1 0000000000000000 100 0 0 10 0
   2: 0100007F:1F90 0100007F:C350 01 00000000:00000000 00:00000000 00000000  1001        0 0 1 0000000000000000 20 4 30 10 -1
   3: 0101A8C0:0801 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1002        0 99 1 0000000000000000 100 0 0 10 0
";

    const TCP6: &[u8] = b"  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000000000000000000000000000:0016 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 1235 1 0000000000000000 100 0 0 10 0
   1: 0000000000000000FFFF00000100007F:0801 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1003        0 1236 1 0000000000000000 100 0 0 10 0
   2: 00000000000000000000000001000000:0801 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1004        0 1237 1 0000000000000000 100 0 0 10 0
";

    #[cfg(target_endian = "little")]
    #[test]
    fn reads_the_ipv4_table() {
        let sockets = parse(TCP, false).unwrap();
        assert_eq!(sockets.len(), 4);
        assert_eq!(sockets[0].addr, IpAddr::from([127, 0, 0, 1]));
        assert_eq!(sockets[0].port, 8080);
        assert_eq!(sockets[0].state, LISTEN);
        assert_eq!(sockets[0].uid, 1000);
        assert_eq!(sockets[1].addr, IpAddr::from([0, 0, 0, 0]));
        assert_eq!(sockets[3].addr, IpAddr::from([192, 168, 1, 1]));
        // The listener of 8080 on the loopback; the connected socket doesn't count.
        assert_eq!(
            listeners(&sockets, 8080),
            vec![Listener {
                loopback: true,
                uid: 1000
            }]
        );
        assert_eq!(
            listeners(&sockets, 22),
            vec![Listener {
                loopback: true,
                uid: 0
            }]
        );
        assert_eq!(
            listeners(&sockets, 2049),
            vec![Listener {
                loopback: false,
                uid: 1002
            }]
        );
        assert_eq!(listeners(&sockets, 1), Vec::new());
    }

    #[cfg(target_endian = "little")]
    #[test]
    fn reads_the_ipv6_table() {
        let sockets = parse(TCP6, true).unwrap();
        assert_eq!(sockets.len(), 3);
        assert_eq!(sockets[0].addr, IpAddr::from(Ipv6Addr::UNSPECIFIED));
        assert_eq!(
            sockets[1].addr,
            IpAddr::from(Ipv4Addr::LOCALHOST.to_ipv6_mapped())
        );
        assert_eq!(sockets[2].addr, IpAddr::from(Ipv6Addr::LOCALHOST));
        // The mapped loopback takes connections to 127.0.0.1; ::1 doesn't.
        assert_eq!(
            listeners(&sockets, 2049),
            vec![
                Listener {
                    loopback: true,
                    uid: 1003
                },
                Listener {
                    loopback: false,
                    uid: 1004
                }
            ]
        );
        assert_eq!(
            listeners(&sockets, 22),
            vec![Listener {
                loopback: true,
                uid: 0
            }]
        );
    }

    #[test]
    fn refuses_what_is_not_a_table() {
        let header = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n";
        for bad in [
            "   0: 0100007F1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000 0 1\n",
            "   0: 0100007G:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000 0 1\n",
            "   0: 0100007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000  x 0 1\n",
            "   0: 0100007F:1F90 00000000:0000 0A\n",
            "   0: 00007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000 0 1\n",
        ] {
            assert_eq!(
                parse(format!("{header}{bad}").as_bytes(), false),
                Err(2),
                "{bad:?}"
            );
        }
        assert_eq!(parse(header.as_bytes(), false), Ok(Vec::new()));
        assert_eq!(parse(b"", false), Ok(Vec::new()));
    }
}
