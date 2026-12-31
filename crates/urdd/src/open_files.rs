//! The limit of open files of the process that serves.
//!
//! Each connection holds a descriptor, and so do the files of the repositories the server
//! holds open, its listeners and the pipes of its workers. A system whose soft limit is low
//! (1,024 is common) leaves a server short of descriptors under load, well before the
//! connections it serves at once ([`Limits::connections`](crate::Limits::connections),
//! 4,096 by default): accepting a connection then fails. So at its start, on Unix, the
//! program raises its soft limit to the hard one, which a process may do without any right,
//! says in its log at `info` what it has, and warns when that stays below the connections
//! it serves at once and a [`MARGIN`]: the hard limit is the system's to raise
//! (`LimitNOFILE=` in a systemd unit). Windows has no such limit: nothing is done there.
//!
//! [`decide`] decides, from the limits it is given; [`raise`] reads and sets the process's
//! own, and logs.

/// The descriptors a server holds besides its connections, counted for the warning: its
/// listeners, its log, the files of the repositories it holds open, the pipes of its
/// workers.
pub const MARGIN: u64 = 256;

/// The limits of open files of a process: `None` for no limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpenFiles {
    /// The soft limit, which the process meets.
    pub soft: Option<u64>,
    /// The hard limit, up to which the process may raise its soft one.
    pub hard: Option<u64>,
}

/// What a server does with its limits of open files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decision {
    /// The soft limit to raise to, if it is raised.
    pub raise_to: Option<u64>,
    /// The descriptors the connections and the [`MARGIN`] need, when the soft limit, raised
    /// as decided, stays below them: what the log warns of.
    pub short_of: Option<u64>,
}

/// What a server that serves `connections` connections at once does with the limits
/// `now`: the soft limit raised to the hard one, or, with no hard limit, to what the
/// connections and the [`MARGIN`] need, if it is below; and warned of if it stays below
/// that.
pub fn decide(now: OpenFiles, connections: u32) -> Decision {
    let needed = u64::from(connections).saturating_add(MARGIN);
    let raise_to = match (now.soft, now.hard) {
        (None, _) => None,
        (Some(soft), Some(hard)) => (soft < hard).then_some(hard),
        // Some systems refuse a soft limit of none, or one past their own bound: raised to
        // what is needed alone.
        (Some(soft), None) => (soft < needed).then_some(needed),
    };
    Decision {
        raise_to,
        short_of: short_of(raise_to.or(now.soft), connections),
    }
}

/// The descriptors `connections` connections and the [`MARGIN`] need, if the soft limit
/// `soft` (`None` for none) is below them.
pub fn short_of(soft: Option<u64>, connections: u32) -> Option<u64> {
    let needed = u64::from(connections).saturating_add(MARGIN);
    soft.filter(|&soft| soft < needed).map(|_| needed)
}

/// Raises the soft limit of open files of the process to what [`decide`] says for
/// `connections` connections at once, and logs it, as the [module documentation](self) says.
/// A raise the system refuses is logged too, the limit left as it is.
#[cfg(unix)]
pub fn raise(connections: u32) {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
    let now = getrlimit(Resource::Nofile);
    let limits = OpenFiles {
        soft: now.current,
        hard: now.maximum,
    };
    let decision = decide(limits, connections);
    let mut soft = now.current;
    if let Some(to) = decision.raise_to {
        let new = Rlimit {
            current: Some(to),
            maximum: now.maximum,
        };
        match setrlimit(Resource::Nofile, new) {
            Ok(()) => soft = Some(to),
            Err(error) => tracing::warn!(
                "can't raise the limit of open files from {} to {to}: {error}",
                shown(soft)
            ),
        }
    }
    tracing::info!(open_files = %shown(soft), "the limit of open files");
    if let Some(needed) = short_of(soft, connections) {
        tracing::warn!(
            "the limit of open files, {}, is below the {needed} that {connections} connections \
             at once need: raise the system's hard limit (`LimitNOFILE=` in a systemd unit), or \
             lower `limits.connections`",
            shown(soft)
        );
    }
}

/// Windows has no limit of open files to raise.
#[cfg(not(unix))]
pub fn raise(connections: u32) {
    let _ = connections;
}

/// A limit, as the log writes it.
#[cfg(unix)]
fn shown(limit: Option<u64>) -> String {
    limit.map_or_else(|| "unlimited".to_owned(), |limit| limit.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn limits(soft: Option<u64>, hard: Option<u64>) -> OpenFiles {
        OpenFiles { soft, hard }
    }

    #[test]
    fn the_soft_limit_rises_to_the_hard_one_and_a_low_one_is_warned_of() {
        let needed = 4096 + MARGIN;
        // The common case: raised to the hard limit, which is enough.
        assert_eq!(
            decide(limits(Some(1024), Some(524_288)), 4096),
            Decision {
                raise_to: Some(524_288),
                short_of: None,
            }
        );
        // A hard limit too low: raised all the same, and warned of.
        assert_eq!(
            decide(limits(Some(1024), Some(2048)), 4096),
            Decision {
                raise_to: Some(2048),
                short_of: Some(needed),
            }
        );
        // At the hard limit already: nothing to raise, still warned of if too low.
        assert_eq!(
            decide(limits(Some(1024), Some(1024)), 4096),
            Decision {
                raise_to: None,
                short_of: Some(needed),
            }
        );
        assert_eq!(
            decide(limits(Some(8192), Some(8192)), 4096),
            Decision {
                raise_to: None,
                short_of: None,
            }
        );
        // No hard limit: raised to what the connections need, if the soft one is below.
        assert_eq!(
            decide(limits(Some(1024), None), 4096),
            Decision {
                raise_to: Some(needed),
                short_of: None,
            }
        );
        assert_eq!(
            decide(limits(Some(65_536), None), 4096),
            Decision {
                raise_to: None,
                short_of: None,
            }
        );
        // No soft limit: nothing to do.
        assert_eq!(
            decide(limits(None, None), 4096),
            Decision {
                raise_to: None,
                short_of: None,
            }
        );
        // The threshold follows the connections, the margin beside them.
        assert_eq!(short_of(Some(1024), 100), None);
        assert_eq!(short_of(Some(356), 100), None);
        assert_eq!(short_of(Some(355), 100), Some(356));
        assert_eq!(short_of(None, u32::MAX), None);
    }
}
