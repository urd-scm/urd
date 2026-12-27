//! The protocol: the bytes of each message, round trips of every message (properties),
//! and the refusal of every body that is not exactly one message.

#![allow(
    clippy::unwrap_used,
    reason = "tests and their helpers, which may panic on a failure"
)]

use proptest::prelude::*;
use urd_privhelper::protocol::{
    CheckedPath, DecodeError, MAX_FRAME, MAX_PATH, MAX_TEXT, PathError, Refusal, Request, Response,
    VERSION, Verb, body_len, frame,
};

fn path(p: &str) -> CheckedPath {
    CheckedPath::new(p.as_bytes()).unwrap()
}

#[test]
fn paths_the_helper_takes() {
    for good in [
        "/a",
        "/home/me/wc",
        "/a/b/c",
        "/.hidden/..x/x..",
        "/a b/\u{e9}",
    ] {
        assert_eq!(path(good).as_bytes(), good.as_bytes());
    }
    let long = format!("/{}", "a".repeat(MAX_PATH - 1));
    assert_eq!(
        CheckedPath::new(long.as_bytes()).unwrap().as_bytes().len(),
        MAX_PATH
    );
    let cases: [(&[u8], PathError); 12] = [
        (b"", PathError::Relative),
        (b"a/b", PathError::Relative),
        (b"./a", PathError::Relative),
        (b"/", PathError::Root),
        (b"//", PathError::Empty),
        (b"/a//b", PathError::Empty),
        (b"/a/", PathError::Empty),
        (b"/a/./b", PathError::Dot),
        (b"/a/..", PathError::Dot),
        (b"/..", PathError::Dot),
        (b"/a\0b", PathError::Nul),
        (b"/.", PathError::Dot),
    ];
    for (bad, why) in cases {
        assert_eq!(
            CheckedPath::new(bad),
            Err(why),
            "{:?}",
            String::from_utf8_lossy(bad)
        );
    }
    let too_long = format!("/{}", "a".repeat(MAX_PATH));
    assert_eq!(
        CheckedPath::new(too_long.as_bytes()),
        Err(PathError::TooLong)
    );
}

#[test]
fn a_path_s_parts() {
    let p = path("/home/me/wc");
    assert_eq!(p.relative(), b"home/me/wc");
    assert_eq!(
        p.components().collect::<Vec<_>>(),
        vec![&b"home"[..], b"me", b"wc"]
    );
    assert!(p.is_under(b"/home"));
    assert!(p.is_under(b"/home/me"));
    assert!(p.is_under(b"/home/me/wc"));
    assert!(!p.is_under(b"/home/me/w"));
    assert!(!p.is_under(b"/hom"));
    assert!(!p.is_under(b"/home/me/wc/x"));
    assert!(!path("/etcetera").is_under(b"/etc"));
    assert!(path("/etc").is_under(b"/etc"));
}

#[test]
fn the_bytes_of_each_request() {
    let cases: Vec<(Request, Vec<u8>)> = vec![
        (
            Request::MountFuse {
                mountpoint: path("/a/b"),
                allow_root: false,
            },
            vec![VERSION, 1, 4, 0, b'/', b'a', b'/', b'b', 0],
        ),
        (
            Request::MountFuse {
                mountpoint: path("/a"),
                allow_root: true,
            },
            vec![VERSION, 1, 2, 0, b'/', b'a', 1],
        ),
        (
            Request::BackingOpen {
                handle: 0x0102_0304,
            },
            vec![VERSION, 2, 4, 3, 2, 1],
        ),
        (
            Request::BackingClose {
                handle: 1,
                id: 0xffff_fffe,
            },
            vec![VERSION, 3, 1, 0, 0, 0, 0xfe, 0xff, 0xff, 0xff],
        ),
        (
            Request::Bind { source: path("/s") },
            vec![VERSION, 4, 2, 0, b'/', b's'],
        ),
        (
            Request::MountNfs {
                port: 0x0801,
                mountpoint: path("/m"),
            },
            vec![VERSION, 5, 1, 8, 2, 0, b'/', b'm'],
        ),
        (Request::Unmount, vec![VERSION, 6]),
    ];
    for (request, bytes) in cases {
        assert_eq!(request.encode(), bytes, "{request:?}");
        assert_eq!(Request::decode(&bytes), Ok(request));
    }
}

#[test]
fn verbs_and_their_descriptors() {
    assert_eq!(Request::Unmount.verb(), Verb::Unmount);
    assert_eq!(Request::Unmount.fds(), 1);
    assert_eq!(Request::BackingOpen { handle: 0 }.fds(), 1);
    assert_eq!(Request::Bind { source: path("/s") }.fds(), 1);
    assert_eq!(Request::BackingClose { handle: 0, id: 0 }.fds(), 0);
    assert_eq!(
        Request::MountFuse {
            mountpoint: path("/m"),
            allow_root: true,
        }
        .fds(),
        0
    );
    assert_eq!(
        Request::MountNfs {
            port: 1,
            mountpoint: path("/m")
        }
        .fds(),
        0
    );
    assert_eq!(Response::Mounted { handle: 1 }.fds(), 1);
    assert_eq!(Response::Done.fds(), 0);
}

#[test]
fn the_bytes_of_each_response() {
    let cases: Vec<(Response, Vec<u8>)> = vec![
        (
            Response::Mounted { handle: 7 },
            vec![VERSION, 0, 7, 0, 0, 0],
        ),
        (
            Response::BackingOpened { id: 9 },
            vec![VERSION, 1, 9, 0, 0, 0],
        ),
        (Response::Done, vec![VERSION, 2]),
        (
            Response::Refused {
                reason: Refusal::Link,
                detail: "l".to_owned(),
            },
            vec![VERSION, 3, 2, 0, 1, 0, b'l'],
        ),
        (
            Response::Unsupported {
                detail: "u".to_owned(),
            },
            vec![VERSION, 4, 1, 0, b'u'],
        ),
        (
            Response::Failed {
                errno: 1,
                detail: String::new(),
            },
            vec![VERSION, 5, 1, 0, 0, 0, 0, 0],
        ),
        (
            Response::Malformed {
                detail: "m".to_owned(),
            },
            vec![VERSION, 6, 1, 0, b'm'],
        ),
    ];
    for (response, bytes) in cases {
        assert_eq!(response.encode(), bytes, "{response:?}");
        assert_eq!(Response::decode(&bytes), Ok(response));
    }
}

#[test]
fn refusal_codes_are_stable_and_distinct() {
    for (i, r) in Refusal::ALL.iter().enumerate() {
        assert_eq!(usize::from(r.code()), i + 1);
        assert_eq!(Refusal::from_code(r.code()), Some(*r));
        assert_ne!(r.name(), "");
    }
    assert_eq!(Refusal::from_code(0), None);
    assert_eq!(Refusal::from_code(21), None);
    assert_eq!(Refusal::RootCaller.code(), 1);
    assert_eq!(Refusal::Moved.code(), 19);
    // Added after the first version: the codes before it keep theirs.
    assert_eq!(Refusal::AllowRoot.code(), 20);
}

#[test]
fn a_long_text_is_cut_at_a_character() {
    let detail = "\u{e9}".repeat(MAX_TEXT); // two bytes each
    let bytes = Response::Unsupported { detail }.encode();
    let Ok(Response::Unsupported { detail }) = Response::decode(&bytes) else {
        panic!("{bytes:?}");
    };
    assert!(detail.len() <= MAX_TEXT);
    assert_eq!(detail.len(), MAX_TEXT);
    assert!(detail.chars().all(|c| c == '\u{e9}'));
}

#[test]
fn bodies_that_are_not_one_request() {
    let cases: Vec<(Vec<u8>, DecodeError)> = vec![
        (vec![], DecodeError::Short),
        (vec![VERSION], DecodeError::Short),
        (vec![2, 6], DecodeError::Version(2)),
        (vec![0, 6], DecodeError::Version(0)),
        (vec![VERSION, 0], DecodeError::Tag(0)),
        (vec![VERSION, 7], DecodeError::Tag(7)),
        (vec![VERSION, 6, 0], DecodeError::Trailing),
        (vec![VERSION, 2, 1, 0, 0], DecodeError::Short),
        (vec![VERSION, 1, 3, 0, b'/', b'a'], DecodeError::Short),
        // `mount-fuse` ends with its flag, 0 or 1.
        (vec![VERSION, 1, 2, 0, b'/', b'a'], DecodeError::Short),
        (vec![VERSION, 1, 2, 0, b'/', b'a', 2], DecodeError::Flag(2)),
        (
            vec![VERSION, 1, 2, 0, b'/', b'a', 0, 0],
            DecodeError::Trailing,
        ),
        (
            vec![VERSION, 1, 2, 0, b'a', b'/'],
            DecodeError::Path(PathError::Relative),
        ),
        (
            vec![VERSION, 4, 3, 0, b'/', b'.', b'.'],
            DecodeError::Path(PathError::Dot),
        ),
        (vec![VERSION, 5, 1, 8], DecodeError::Short),
    ];
    for (bytes, error) in cases {
        assert_eq!(Request::decode(&bytes), Err(error), "{bytes:?}");
    }
}

#[test]
fn bodies_that_are_not_one_response() {
    let cases: Vec<(Vec<u8>, DecodeError)> = vec![
        (vec![VERSION, 7], DecodeError::Tag(7)),
        (vec![VERSION, 2, 0], DecodeError::Trailing),
        (vec![VERSION, 3, 0, 0, 0, 0], DecodeError::Refusal(0)),
        (vec![VERSION, 3, 99, 0, 0, 0], DecodeError::Refusal(99)),
        (vec![VERSION, 4, 2, 0, 0xff, 0xfe], DecodeError::Text),
        (vec![VERSION, 4, 2, 0, b'a'], DecodeError::Short),
    ];
    for (bytes, error) in cases {
        assert_eq!(Response::decode(&bytes), Err(error), "{bytes:?}");
    }
    let mut long = vec![VERSION, 4];
    let n = u16::try_from(MAX_TEXT + 1).unwrap();
    long.extend_from_slice(&n.to_le_bytes());
    long.extend(std::iter::repeat_n(b'a', MAX_TEXT + 1));
    assert_eq!(Response::decode(&long), Err(DecodeError::Text));
}

#[test]
fn frames() {
    assert_eq!(frame(&[VERSION, 6]), vec![2, 0, 0, 0, VERSION, 6]);
    assert_eq!(body_len([2, 0, 0, 0]), Ok(2));
    let max = u32::try_from(MAX_FRAME).unwrap();
    assert_eq!(body_len(max.to_le_bytes()), Ok(MAX_FRAME));
    assert_eq!(
        body_len((max + 1).to_le_bytes()),
        Err(DecodeError::Length(max + 1))
    );
    assert_eq!(body_len([1, 0, 0, 0]), Err(DecodeError::Length(1)));
    assert_eq!(body_len([0, 0, 0, 0]), Err(DecodeError::Length(0)));
    assert_eq!(
        body_len([0xff, 0xff, 0xff, 0xff]),
        Err(DecodeError::Length(u32::MAX))
    );
}

fn any_path() -> impl Strategy<Value = CheckedPath> {
    proptest::collection::vec(
        proptest::collection::vec(
            any::<u8>().prop_filter("no / or NUL", |b| *b != b'/' && *b != 0),
            1..12,
        )
        .prop_filter("not . or ..", |c| c != b"." && c != b".."),
        1..8,
    )
    .prop_map(|components| {
        let mut bytes = Vec::new();
        for c in components {
            bytes.push(b'/');
            bytes.extend(c);
        }
        CheckedPath::new(&bytes).unwrap()
    })
}

fn any_request() -> impl Strategy<Value = Request> {
    prop_oneof![
        (any_path(), any::<bool>()).prop_map(|(mountpoint, allow_root)| Request::MountFuse {
            mountpoint,
            allow_root
        }),
        any::<u32>().prop_map(|handle| Request::BackingOpen { handle }),
        (any::<u32>(), any::<u32>()).prop_map(|(handle, id)| Request::BackingClose { handle, id }),
        any_path().prop_map(|source| Request::Bind { source }),
        (any::<u16>(), any_path())
            .prop_map(|(port, mountpoint)| Request::MountNfs { port, mountpoint }),
        Just(Request::Unmount),
    ]
}

fn any_response() -> impl Strategy<Value = Response> {
    let text = ".{0,40}";
    prop_oneof![
        any::<u32>().prop_map(|handle| Response::Mounted { handle }),
        any::<u32>().prop_map(|id| Response::BackingOpened { id }),
        Just(Response::Done),
        (proptest::sample::select(Refusal::ALL.to_vec()), text)
            .prop_map(|(reason, detail)| Response::Refused { reason, detail }),
        text.prop_map(|detail| Response::Unsupported { detail }),
        (any::<i32>(), text).prop_map(|(errno, detail)| Response::Failed { errno, detail }),
        text.prop_map(|detail| Response::Malformed { detail }),
    ]
}

proptest! {
    #[test]
    fn every_request_comes_back(request in any_request()) {
        let body = request.encode();
        prop_assert!(body.len() <= MAX_FRAME);
        prop_assert_eq!(Request::decode(&body), Ok(request));
        let framed = frame(&body);
        prop_assert_eq!(body_len(framed[..4].try_into().unwrap()), Ok(body.len()));
        prop_assert_eq!(&framed[4..], &body[..]);
    }

    #[test]
    fn every_response_comes_back(response in any_response()) {
        let body = response.encode();
        prop_assert!(body.len() <= MAX_FRAME);
        prop_assert_eq!(Response::decode(&body), Ok(response));
    }

    #[test]
    fn a_body_cut_short_or_lengthened_is_refused(request in any_request(), extra in any::<u8>()) {
        let body = request.encode();
        for n in 0..body.len() {
            prop_assert!(Request::decode(&body[..n]).is_err());
        }
        let mut longer = body.clone();
        longer.push(extra);
        prop_assert_eq!(Request::decode(&longer), Err(DecodeError::Trailing));
    }

    #[test]
    fn any_bytes_decode_or_are_refused_and_what_decodes_encodes_back(bytes in proptest::collection::vec(any::<u8>(), 0..64)) {
        if let Ok(request) = Request::decode(&bytes) {
            prop_assert_eq!(request.encode(), bytes.clone());
        }
        if let Ok(response) = Response::decode(&bytes) {
            prop_assert_eq!(response.encode(), bytes);
        }
    }
}
