//! The port of an NFS mount stays the daemon's for the mount's whole life: the kernel's
//! client connects again to whatever listens there, so a port let go while the mount
//! stands could be taken by another user's server. Mounted through Urd's privileged helper
//! where one answers, else as root or through `sudo`.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read as _;
use std::net::{Ipv4Addr, TcpStream};

use urd_node::mount::{MountedBy, ServeOptions};
use urd_vfs::MemSource;

use crate::support::{Place, Scratch, build, can_mount, file, one_at_a_time, runtime};

/// Whether something listens on `port` of the loopback.
fn listening(port: u16) -> bool {
    TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_ok()
}

#[test]
fn the_listener_outlives_every_request_until_the_unmount() {
    if !can_mount() {
        return;
    }
    let _one = one_at_a_time();
    let scratch = Scratch::new("listener");
    let mut kept = BTreeMap::new();
    kept.insert("held".to_owned(), file(&vec![b'h'; 300_000]));
    let source = MemSource::new();
    let base = build(&source, &kept);
    let place = Place::new(&scratch.path("state"), source, base);
    let top = scratch.path("top");
    let rt = runtime();
    let helper = urd_node::helper::HelperLink::connect().is_some();
    let served = rt.block_on(place.serve(&top, ServeOptions::default()));
    let port = served.port();
    if helper {
        assert_eq!(served.mounted_by(), Some(MountedBy::Helper));
    } else {
        assert_ne!(served.mounted_by(), Some(MountedBy::Helper));
    }
    for round in 0..200 {
        let path = top.join(format!("f{round}"));
        fs::write(&path, round.to_string()).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), round.to_string());
        assert!(listening(port), "after request {round}");
    }
    // A program that holds a file keeps the mount, lazily unmounted, and so the port.
    let mut held = fs::File::open(top.join("held")).unwrap();
    let error = rt.block_on(served.unmount()).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::ResourceBusy, "{error}");
    assert!(listening(port), "the mount still stands");
    let mut bytes = Vec::new();
    held.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes.len(), 300_000);
    drop(held);
    // The daemon's end ends it.
    drop(rt);

    // Unused, the mount goes at once, and the port with it.
    let rt = runtime();
    let again = Place::new(&scratch.path("again"), place.source.clone(), place.base);
    let top = scratch.path("top-again");
    let served = rt.block_on(again.serve(&top, ServeOptions::default()));
    let port = served.port();
    assert_eq!(fs::read(top.join("held")).unwrap().len(), 300_000);
    rt.block_on(served.unmount()).unwrap();
    assert!(!listening(port));
}
