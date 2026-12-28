#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a test, which panics on a failure"
)]

use std::io;

use proptest::prelude::*;

use super::*;

const LIMITS: Limits = Limits {
    max_bytes: 1000,
    max_work: 0x0102_0304_0506_0708,
    max_unparsed: 0x0a0b,
};

fn merge<'a>(base: &'a [u8], ours: &'a [u8], theirs: &'a [u8]) -> Request<'a> {
    Request::Merge(MergeRequest {
        language: Language::Rust,
        limits: LIMITS,
        base,
        ours,
        theirs,
    })
}

/// The body of a frame, checked to start with its length.
fn body(frame: &[u8]) -> &[u8] {
    let length = u32::from_le_bytes(frame[..4].try_into().unwrap());
    assert_eq!(length as usize, frame.len() - 4, "the length of the frame");
    &frame[4..]
}

#[test]
fn a_merge_request_is_these_bytes() {
    let frame = encode_request(&merge(b"a", b"bc", b""));
    let mut expected = vec![1, 4];
    expected.extend_from_slice(b"rust");
    expected.extend_from_slice(&1000u32.to_le_bytes());
    expected.extend_from_slice(&[8, 7, 6, 5, 4, 3, 2, 1]);
    expected.extend_from_slice(&[0x0b, 0x0a]);
    expected.extend_from_slice(&[1, 0, 0, 0, b'a']);
    expected.extend_from_slice(&[2, 0, 0, 0, b'b', b'c']);
    expected.extend_from_slice(&[0, 0, 0, 0]);
    assert_eq!(body(&frame), expected);
    assert_eq!(
        decode_request(&expected),
        Ok(merge(b"a", b"bc", b"")),
        "and back"
    );
}

#[test]
fn answers_are_these_bytes() {
    let cases: [(Reply<'_>, &[u8]); 6] = [
        (Reply::Clean(b"merged"), b"\x00merged"),
        (Reply::Clean(b""), b"\x00"),
        (Reply::Conflicts, b"\x01"),
        (Reply::NotHandled(NotHandled::TooMuchWork), b"\x02\x03"),
        (
            Reply::NotHandled(NotHandled::Unparsable(Side::Theirs)),
            b"\x02\x04\x02",
        ),
        (
            Reply::NotHandled(NotHandled::LanguageNotBuilt(Language::Go)),
            b"\x02\x01\x02go",
        ),
    ];
    for (reply, expected) in cases {
        let frame = encode_reply(&reply);
        assert_eq!(body(&frame), expected, "{reply:?}");
        assert_eq!(decode_reply(expected), Ok(reply), "{reply:?} back");
    }
}

#[test]
fn every_reason_not_handled_goes_and_comes_back() {
    let mut reasons = vec![
        NotHandled::UnknownLanguage,
        NotHandled::TooLarge,
        NotHandled::TooMuchWork,
        NotHandled::ResultUnparsable,
        NotHandled::ChangeLost,
        NotHandled::NoSeparator,
        NotHandled::GrammarRefused,
    ];
    reasons.extend([Side::Base, Side::Ours, Side::Theirs].map(NotHandled::Unparsable));
    reasons.extend(
        Language::ALL
            .iter()
            .map(|&l| NotHandled::LanguageNotBuilt(l)),
    );
    for why in reasons {
        let frame = encode_reply(&Reply::NotHandled(why));
        assert_eq!(decode_reply(body(&frame)), Ok(Reply::NotHandled(why)));
    }
}

#[test]
fn a_hello_is_its_mark_and_a_status() {
    let ready = encode_hello(Hello::Ready);
    assert_eq!(body(&ready), b"urd-sx01\x00");
    assert_eq!(decode_hello(body(&ready)), Ok(Hello::Ready));
    let failed = Hello::Failed {
        step: SetupStep::Filter,
        errno: 22,
    };
    let frame = encode_hello(failed);
    assert_eq!(body(&frame), b"urd-sx01\x03\x16\x00\x00\x00");
    assert_eq!(decode_hello(body(&frame)), Ok(failed));
    // What another program writes on its output is no hello.
    assert_eq!(
        decode_hello(b"\nrunning 0 tests\n"),
        Err(FrameError::NotHello)
    );
    assert_eq!(decode_hello(b"urd-sx"), Err(FrameError::NotHello));
    assert_eq!(decode_hello(b"urd-sx02\x00"), Err(FrameError::NotHello));
    assert_eq!(decode_hello(b"urd-sx01"), Err(FrameError::Truncated));
    assert_eq!(decode_hello(b"urd-sx01\x00\x00"), Err(FrameError::Trailing));
    assert_eq!(decode_hello(b"urd-sx01\x04"), Err(FrameError::UnknownCode));
}

#[test]
fn a_body_cut_short_or_followed_by_more_does_not_decode() {
    let frame = encode_request(&merge(b"base", b"ours", b"theirs"));
    let whole = body(&frame);
    for cut in 0..whole.len() {
        assert!(decode_request(&whole[..cut]).is_err(), "cut at {cut}");
    }
    let mut longer = whole.to_vec();
    longer.push(0);
    assert_eq!(decode_request(&longer), Err(FrameError::Trailing));

    for reply in [
        Reply::Conflicts,
        Reply::NotHandled(NotHandled::Unparsable(Side::Ours)),
        Reply::NotHandled(NotHandled::LanguageNotBuilt(Language::Rust)),
    ] {
        let frame = encode_reply(&reply);
        let whole = body(&frame);
        for cut in 0..whole.len() {
            assert!(
                decode_reply(&whole[..cut]).is_err(),
                "{reply:?} cut at {cut}"
            );
        }
        let mut longer = whole.to_vec();
        longer.push(0);
        assert_eq!(
            decode_reply(&longer),
            Err(FrameError::Trailing),
            "{reply:?}"
        );
    }
}

#[test]
fn lengths_codes_and_names_past_their_bounds_do_not_decode() {
    let header = |name: &[u8], max_bytes: u32| {
        let mut body = vec![1, u8::try_from(name.len()).unwrap()];
        body.extend_from_slice(name);
        body.extend_from_slice(&max_bytes.to_le_bytes());
        body.extend_from_slice(&[0; 10]);
        body
    };
    let empty_inputs = [0u8; 12];
    let with_inputs = |mut body: Vec<u8>, inputs: &[u8]| {
        body.extend_from_slice(inputs);
        body
    };
    let good = with_inputs(header(b"rust", 0), &empty_inputs);
    assert!(decode_request(&good).is_ok());
    // A limit past the largest input.
    let max = u32::try_from(MAX_INPUT).unwrap();
    assert!(decode_request(&with_inputs(header(b"rust", max), &empty_inputs)).is_ok());
    assert_eq!(
        decode_request(&with_inputs(header(b"rust", max + 1), &empty_inputs)),
        Err(FrameError::TooLarge)
    );
    // An input longer than the bound, whatever follows.
    let mut long = (max + 1).to_le_bytes().to_vec();
    long.extend_from_slice(&[0; 8]);
    assert_eq!(
        decode_request(&with_inputs(header(b"rust", 0), &long)),
        Err(FrameError::TooLarge)
    );
    // A name: empty, too long, of no language, or an alias rather than the name.
    assert_eq!(
        decode_request(&with_inputs(header(b"", 0), &empty_inputs)),
        Err(FrameError::TooLarge)
    );
    let long_name = [b'a'; MAX_NAME + 1];
    assert_eq!(
        decode_request(&with_inputs(header(&long_name, 0), &empty_inputs)),
        Err(FrameError::TooLarge)
    );
    for name in [&b"cobol"[..], b"rs", b"Rust"] {
        assert_eq!(
            decode_request(&with_inputs(header(name, 0), &empty_inputs)),
            Err(FrameError::UnknownLanguage),
            "{}",
            String::from_utf8_lossy(name)
        );
    }
    // Kinds and codes no frame has.
    for kind in [0u8, 2, 0xef, 0xff] {
        let mut body = good.clone();
        body[0] = kind;
        assert_eq!(
            decode_request(&body),
            Err(FrameError::UnknownCode),
            "{kind}"
        );
    }
    assert_eq!(decode_request(&[]), Err(FrameError::Truncated));
    assert_eq!(decode_reply(&[]), Err(FrameError::Truncated));
    for body in [&b"\x03"[..], b"\x02\x09", b"\x02\x04\x03", b"\xff"] {
        assert_eq!(decode_reply(body), Err(FrameError::UnknownCode), "{body:?}");
    }
    // A clean answer longer than the bound.
    let mut clean = vec![0; MAX_CLEAN + 2];
    clean[0] = 0;
    assert_eq!(decode_reply(&clean), Err(FrameError::TooLarge));
    assert_eq!(
        decode_reply(&clean[..=MAX_CLEAN]),
        Ok(Reply::Clean(&clean[1..=MAX_CLEAN]))
    );
}

/// A reader that gives its bytes, then fails if it is read further.
struct Exactly<'a>(&'a [u8]);

impl io::Read for Exactly<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.0.is_empty() {
            return Err(io::Error::other("read past what the frame needed"));
        }
        let length = buf.len().min(self.0.len()).min(3);
        buf[..length].copy_from_slice(&self.0[..length]);
        self.0 = &self.0[length..];
        Ok(length)
    }
}

#[test]
fn a_frame_is_read_whole_and_no_further() {
    let frame = encode_reply(&Reply::Clean(b"some merged text"));
    let body = read_frame(&mut Exactly(&frame), MAX_ANSWER).unwrap();
    assert_eq!(body.as_deref(), Some(&frame[4..]));

    // A length past the bound is refused before the body is read or allocated.
    let huge = u32::MAX.to_le_bytes();
    let error = read_frame(&mut Exactly(&huge), MAX_ANSWER).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    let error = read_frame(&mut Exactly(&frame[..4]), frame.len() - 5).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);

    // The end of the stream before a frame, and in one.
    assert_eq!(read_frame(&mut &[][..], MAX_ANSWER).unwrap(), None);
    for cut in 1..frame.len() {
        let error = read_frame(&mut &frame[..cut], MAX_ANSWER).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof, "cut at {cut}");
    }
}

#[test]
fn the_bounds_hold_the_largest_frames() {
    let input = vec![b'x'; MAX_INPUT];
    let longest = Language::ALL
        .iter()
        .copied()
        .max_by_key(|language| language.name().len())
        .unwrap();
    let request = Request::Merge(MergeRequest {
        language: longest,
        limits: Limits::default(),
        base: &input,
        ours: &input,
        theirs: &input,
    });
    let frame = encode_request(&request);
    assert!(frame.len() - 4 <= MAX_REQUEST);
    assert_eq!(decode_request(&frame[4..]), Ok(request));
    let merged = vec![b'y'; MAX_CLEAN];
    let frame = encode_reply(&Reply::Clean(&merged));
    assert_eq!(frame.len() - 4, MAX_ANSWER);
    assert!(longest.name().len() <= MAX_NAME);
    assert_eq!(Limits::default().max_bytes, MAX_INPUT);
}

fn language() -> impl Strategy<Value = Language> {
    proptest::sample::select(Language::ALL)
}

fn reason() -> impl Strategy<Value = NotHandled> {
    prop_oneof![
        Just(NotHandled::UnknownLanguage),
        language().prop_map(NotHandled::LanguageNotBuilt),
        Just(NotHandled::TooLarge),
        Just(NotHandled::TooMuchWork),
        proptest::sample::select(&[Side::Base, Side::Ours, Side::Theirs][..])
            .prop_map(NotHandled::Unparsable),
        Just(NotHandled::ResultUnparsable),
        Just(NotHandled::ChangeLost),
        Just(NotHandled::NoSeparator),
        Just(NotHandled::GrammarRefused),
    ]
}

proptest! {
    #[test]
    fn a_request_decodes_to_what_was_encoded(
        language in language(),
        max_bytes in 0..=MAX_INPUT,
        max_work: u64,
        max_unparsed: u16,
        base in proptest::collection::vec(any::<u8>(), 0..64),
        ours in proptest::collection::vec(any::<u8>(), 0..64),
        theirs in proptest::collection::vec(any::<u8>(), 0..64),
    ) {
        let request = Request::Merge(MergeRequest {
            language,
            limits: Limits { max_bytes, max_work, max_unparsed },
            base: &base,
            ours: &ours,
            theirs: &theirs,
        });
        let frame = encode_request(&request);
        prop_assert_eq!(decode_request(body(&frame)), Ok(request));
    }

    #[test]
    fn an_answer_decodes_to_what_was_encoded(
        merged in proptest::collection::vec(any::<u8>(), 0..64),
        why in reason(),
        pick in 0..3u8,
    ) {
        let reply = match pick {
            0 => Reply::Clean(&merged),
            1 => Reply::Conflicts,
            _ => Reply::NotHandled(why),
        };
        let frame = encode_reply(&reply);
        prop_assert_eq!(decode_reply(body(&frame)), Ok(reply));
    }

    /// Whatever decodes is the one encoding of its value.
    #[test]
    fn whatever_decodes_encodes_to_the_same_bytes(
        bytes in proptest::collection::vec(any::<u8>(), 0..48),
    ) {
        if let Ok(request) = decode_request(&bytes) {
            let frame = encode_request(&request);
            prop_assert_eq!(body(&frame), &bytes[..]);
        }
        if let Ok(reply) = decode_reply(&bytes) {
            let frame = encode_reply(&reply);
            prop_assert_eq!(body(&frame), &bytes[..]);
        }
        if let Ok(hello) = decode_hello(&bytes) {
            let frame = encode_hello(hello);
            prop_assert_eq!(body(&frame), &bytes[..]);
        }
    }
}
