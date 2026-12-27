//! The link to the helper, against a fake helper that answers as each test says.

use urd_privhelper::fake::{Fake, Step};
use urd_privhelper::protocol::{Refusal, Request, Response};

use super::*;

#[test]
fn a_refusal_keeps_the_connection_and_a_lost_one_ends_it() {
    let (client, fake) = Fake::scripted(vec![
        Step::answer(Response::Refused {
            reason: Refusal::NotOwner,
            detail: "not yours".to_owned(),
        }),
        Step::answer(Response::Unsupported {
            detail: "no passthrough".to_owned(),
        }),
        Step::Die,
    ]);
    let link = HelperLink::from_client(client);
    let at = Path::new("/home/me/wc");
    assert!(matches!(
        link.mount_fuse(at, false),
        Err(Error::Refused {
            reason: Refusal::NotOwner,
            ..
        })
    ));
    assert!(link.is_open());
    assert!(matches!(
        link.backing_close(1, 2),
        Err(Error::Unsupported(_))
    ));
    assert!(link.is_open());
    assert!(matches!(link.mount_fuse(at, true), Err(Error::Io(_))));
    assert!(!link.is_open());
    // Every call after fails at once, without asking.
    assert!(matches!(link.backing_close(1, 2), Err(Error::Io(_))));
    let got: Vec<Request> = fake.finish().into_iter().map(|got| got.request).collect();
    assert_eq!(got.len(), 3);
    assert!(matches!(
        &got[2],
        Request::MountFuse {
            allow_root: true,
            ..
        }
    ));
}
