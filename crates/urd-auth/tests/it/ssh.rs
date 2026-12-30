//! SSH public keys and signatures, read strictly and checked: the signatures `ssh-keygen`
//! made verify, and any change to one, any type of key but those accepted, any other
//! namespace or hash is refused. The vectors and how they were made: `tests/fixtures/ssh`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::Signer as _;
use sha2::{Digest as _, Sha256};
use urd_auth::ssh::{HashAlgorithm, Key, KeyLine, KeyType, Signature, SshError, armor, dearmor};

/// The message the vectors of `ssh-keygen` sign.
const MESSAGE: &[u8] = include_bytes!("../fixtures/ssh/message");

/// The namespace they sign it in.
const NAMESPACE: &str = "urd-login";

/// The message of OpenSSH's own vectors, and their namespace.
const OPENSSH_MESSAGE: &[u8] = include_bytes!("../fixtures/ssh/openssh/signed-data");
const OPENSSH_NAMESPACE: &str = "unittest";

/// A vector: its public key, its signature, the hash it signs with, its namespace and
/// message, and the fingerprint `ssh-keygen -l` gives its key.
struct Vector {
    name: &'static str,
    public: &'static str,
    signature: &'static str,
    hash: HashAlgorithm,
    namespace: &'static str,
    message: &'static [u8],
    key_type: KeyType,
    fingerprint: &'static str,
}

/// Every vector that verifies.
fn good() -> Vec<Vector> {
    vec![
        Vector {
            name: "ed25519",
            public: include_str!("../fixtures/ssh/ed25519.pub"),
            signature: include_str!("../fixtures/ssh/ed25519.sig"),
            hash: HashAlgorithm::Sha512,
            namespace: NAMESPACE,
            message: MESSAGE,
            key_type: KeyType::Ed25519,
            fingerprint: "SHA256:8J3P+eRht6KkJX8ERklhmVZWhCeNp0tk6bqgpbj252Y",
        },
        Vector {
            name: "ed25519-sha256",
            public: include_str!("../fixtures/ssh/ed25519.pub"),
            signature: include_str!("../fixtures/ssh/ed25519-sha256.sig"),
            hash: HashAlgorithm::Sha256,
            namespace: NAMESPACE,
            message: MESSAGE,
            key_type: KeyType::Ed25519,
            fingerprint: "SHA256:8J3P+eRht6KkJX8ERklhmVZWhCeNp0tk6bqgpbj252Y",
        },
        Vector {
            name: "ecdsa",
            public: include_str!("../fixtures/ssh/ecdsa.pub"),
            signature: include_str!("../fixtures/ssh/ecdsa.sig"),
            hash: HashAlgorithm::Sha512,
            namespace: NAMESPACE,
            message: MESSAGE,
            key_type: KeyType::EcdsaP256,
            fingerprint: "SHA256:v/NiXbENAn3eyRu++wbVySXh4wQnqq1rAlRphZuHLHY",
        },
        Vector {
            name: "ecdsa-sha256",
            public: include_str!("../fixtures/ssh/ecdsa.pub"),
            signature: include_str!("../fixtures/ssh/ecdsa-sha256.sig"),
            hash: HashAlgorithm::Sha256,
            namespace: NAMESPACE,
            message: MESSAGE,
            key_type: KeyType::EcdsaP256,
            fingerprint: "SHA256:v/NiXbENAn3eyRu++wbVySXh4wQnqq1rAlRphZuHLHY",
        },
        Vector {
            name: "ed25519_sk",
            public: include_str!("../fixtures/ssh/openssh/ed25519_sk.pub"),
            signature: include_str!("../fixtures/ssh/openssh/ed25519_sk.sig"),
            hash: HashAlgorithm::Sha512,
            namespace: OPENSSH_NAMESPACE,
            message: OPENSSH_MESSAGE,
            key_type: KeyType::SkEd25519,
            fingerprint: "SHA256:pbI9wlyrFSsUbp+GTiIAOqNMvoajbF2tHsPMECyrMYU",
        },
        Vector {
            name: "ecdsa_sk",
            public: include_str!("../fixtures/ssh/openssh/ecdsa_sk.pub"),
            signature: include_str!("../fixtures/ssh/openssh/ecdsa_sk.sig"),
            hash: HashAlgorithm::Sha512,
            namespace: OPENSSH_NAMESPACE,
            message: OPENSSH_MESSAGE,
            key_type: KeyType::SkEcdsaP256,
            fingerprint: "SHA256:/ALxJUlmDPE0gxeL1nZip4oXm1VG1qmR2xL5iUzZD1A",
        },
    ]
}

/// The text of `name`'s error code, or a panic if `result` is no error.
fn code<T: std::fmt::Debug>(result: Result<T, SshError>) -> &'static str {
    match result {
        Ok(value) => panic!("no error, but {value:?}"),
        Err(error) => error.code(),
    }
}

/// Parses and checks `blob` as the signature of `vector`.
fn check_blob(vector: &Vector, blob: &[u8]) -> Result<(), SshError> {
    Signature::from_blob(blob)?.verify(vector.namespace, vector.message)
}

/// Parses and checks `text` as the signature of `vector`.
fn check_armored(vector: &Vector, text: &str) -> Result<(), SshError> {
    Signature::from_armored(text)?.verify(vector.namespace, vector.message)
}

#[test]
fn the_signatures_of_ssh_keygen_verify_and_name_their_key() {
    for vector in good() {
        let signature = Signature::from_armored(vector.signature)
            .unwrap_or_else(|error| panic!("{}: {error}", vector.name));
        let line: KeyLine = vector.public.parse().unwrap();
        assert_eq!(signature.key(), &line.key, "{}", vector.name);
        assert_eq!(
            signature.key().key_type(),
            vector.key_type,
            "{}",
            vector.name
        );
        assert_eq!(
            signature.key().fingerprint(),
            vector.fingerprint,
            "{}",
            vector.name
        );
        assert_eq!(signature.namespace(), vector.namespace, "{}", vector.name);
        assert_eq!(signature.hash(), vector.hash, "{}", vector.name);
        signature
            .verify(vector.namespace, vector.message)
            .unwrap_or_else(|error| panic!("{}: {error}", vector.name));
        // The binary form reads the same.
        let blob = dearmor(vector.signature).unwrap();
        assert_eq!(Signature::from_blob(&blob).unwrap(), signature);
        // And is armored again as ssh-keygen armors it.
        assert_eq!(armor(&blob), vector.signature, "{}", vector.name);
    }
}

#[test]
fn every_changed_byte_truncation_or_trailing_byte_of_a_signature_is_refused() {
    for vector in good() {
        let blob = dearmor(vector.signature).unwrap();
        check_blob(&vector, &blob).unwrap();
        for at in 0..blob.len() {
            for flip in [0x01, 0x80, 0xff] {
                let mut changed = blob.clone();
                changed[at] ^= flip;
                assert!(
                    check_blob(&vector, &changed).is_err(),
                    "{}: byte {at} ^ {flip:#x} passed",
                    vector.name
                );
            }
        }
        for len in 0..blob.len() {
            assert!(
                check_blob(&vector, &blob[..len]).is_err(),
                "{}: {len}",
                vector.name
            );
        }
        for extra in [0_u8, 1, 0xff] {
            let mut longer = blob.clone();
            longer.push(extra);
            assert!(check_blob(&vector, &longer).is_err(), "{}", vector.name);
        }
    }
}

#[test]
fn every_changed_letter_truncation_or_trailing_letter_of_an_armored_signature_is_refused() {
    for vector in good() {
        let text = vector.signature;
        check_armored(&vector, text).unwrap();
        // Without its last line end, it is the same signature.
        check_armored(&vector, text.strip_suffix('\n').unwrap()).unwrap();
        let bytes = text.as_bytes();
        for at in 0..bytes.len() {
            for other in *b"Aa0+=\n \r-" {
                if bytes[at] == other {
                    continue;
                }
                let mut changed = bytes.to_vec();
                changed[at] = other;
                let changed = String::from_utf8(changed).unwrap();
                assert!(
                    check_armored(&vector, &changed).is_err(),
                    "{}: letter {at} as {:?} passed",
                    vector.name,
                    char::from(other)
                );
            }
        }
        for len in 0..text.len() - 1 {
            assert!(
                check_armored(&vector, &text[..len]).is_err(),
                "{}: {len}",
                vector.name
            );
        }
        for extra in ["\n", " ", "A", "\r\n"] {
            let longer = format!("{text}{extra}");
            assert!(
                check_armored(&vector, &longer).is_err(),
                "{}: {extra:?}",
                vector.name
            );
        }
        // Nothing may come before it either.
        assert!(check_armored(&vector, &format!("\n{text}")).is_err());
        assert!(check_armored(&vector, &format!(" {text}")).is_err());
    }
}

#[test]
fn a_signature_of_other_bytes_or_in_another_namespace_is_refused() {
    for vector in good() {
        let signature = Signature::from_armored(vector.signature).unwrap();
        let mut other = vector.message.to_vec();
        other.push(b'!');
        assert_eq!(
            signature.verify(vector.namespace, &other),
            Err(SshError::BadSignature),
            "{}",
            vector.name
        );
        assert_eq!(
            signature.verify(vector.namespace, &vector.message[1..]),
            Err(SshError::BadSignature),
            "{}",
            vector.name
        );
        assert_eq!(
            code(signature.verify("git", vector.message)),
            "wrong-namespace",
            "{}",
            vector.name
        );
    }
    let git = Signature::from_armored(include_str!("../fixtures/ssh/ed25519-other-namespace.sig"))
        .unwrap();
    assert_eq!(git.namespace(), "git");
    assert_eq!(
        git.verify(NAMESPACE, MESSAGE),
        Err(SshError::WrongNamespace {
            found: "git".to_owned(),
            expected: NAMESPACE.to_owned(),
        })
    );
    // Its own namespace, it verifies in.
    git.verify("git", MESSAGE).unwrap();
}

#[test]
fn keys_of_other_types_are_refused_with_the_types_accepted() {
    for (name, signature, found) in [
        ("rsa", include_str!("../fixtures/ssh/rsa.sig"), "ssh-rsa"),
        (
            "ecdsa384",
            include_str!("../fixtures/ssh/ecdsa384.sig"),
            "ecdsa-sha2-nistp384",
        ),
        (
            "mldsa44-ed25519",
            include_str!("../fixtures/ssh/openssh/mldsa44-ed25519.sig"),
            "ssh-mldsa44-ed25519",
        ),
    ] {
        let error = Signature::from_armored(signature).unwrap_err();
        assert_eq!(error.code(), "unsupported-key", "{name}");
        let text = error.to_string();
        assert!(text.contains(found), "{name}: {text}");
        for accepted in KeyType::ALL {
            assert!(text.contains(accepted.name()), "{name}: {text}");
        }
    }
    for (name, public) in [
        ("rsa", include_str!("../fixtures/ssh/rsa.pub")),
        ("ecdsa384", include_str!("../fixtures/ssh/ecdsa384.pub")),
        (
            "mldsa44-ed25519",
            include_str!("../fixtures/ssh/openssh/mldsa44-ed25519.pub"),
        ),
    ] {
        assert_eq!(code(public.parse::<KeyLine>()), "unsupported-key", "{name}");
    }
    // A key accepted, with a signature of WebAuthn, which is not.
    let webauthn = include_str!("../fixtures/ssh/openssh/ecdsa_sk_webauthn.sig");
    assert_eq!(code(Signature::from_armored(webauthn)), "unsupported-key");
    let key: KeyLine = include_str!("../fixtures/ssh/openssh/ecdsa_sk_webauthn.pub")
        .parse()
        .unwrap();
    assert_eq!(key.key.key_type(), KeyType::SkEcdsaP256);
}

#[test]
fn the_names_of_the_types_accepted_are_those_of_openssh() {
    let names: Vec<&str> = KeyType::ALL.iter().map(|kind| kind.name()).collect();
    assert_eq!(
        names,
        [
            "ssh-ed25519",
            "ecdsa-sha2-nistp256",
            "sk-ssh-ed25519@openssh.com",
            "sk-ecdsa-sha2-nistp256@openssh.com"
        ]
    );
    assert!(!KeyType::Ed25519.is_hardware());
    assert!(!KeyType::EcdsaP256.is_hardware());
    assert!(KeyType::SkEd25519.is_hardware());
    assert!(KeyType::SkEcdsaP256.is_hardware());
}

#[test]
fn public_key_lines_read_as_ssh_keygen_writes_them() {
    for vector in good() {
        let line: KeyLine = vector.public.parse().unwrap();
        assert_eq!(line.key.key_type(), vector.key_type, "{}", vector.name);
        assert_eq!(
            line.key.fingerprint(),
            vector.fingerprint,
            "{}",
            vector.name
        );
        // Written again: the type, the key and the comment, one space apart.
        assert_eq!(format!("{line}\n"), vector.public, "{}", vector.name);
        // A key alone is the line without its comment.
        let key: Key = vector.public.parse().unwrap();
        assert_eq!(key, line.key);
        assert!(vector.public.starts_with(&format!("{key} ")));
        assert_eq!(Key::from_blob(key.blob()).unwrap(), key);
    }
    let ed25519: KeyLine = include_str!("../fixtures/ssh/ed25519.pub").parse().unwrap();
    assert_eq!(ed25519.comment, "urd test key");
    // Without a comment, and with tabs or several spaces between the parts.
    let bare = ed25519.key.to_string();
    let read: KeyLine = bare.parse().unwrap();
    assert_eq!(read.comment, "");
    assert_eq!(read.to_string(), bare);
    let spaced = bare.replacen(' ', " \t ", 1);
    assert_eq!(spaced.parse::<KeyLine>().unwrap().key, ed25519.key);
    // The application of a hardware key is read.
    let sk: KeyLine = include_str!("../fixtures/ssh/openssh/ed25519_sk.pub")
        .parse()
        .unwrap();
    assert_eq!(sk.key.application(), Some(&b"ssh:"[..]));
    assert_eq!(ed25519.key.application(), None);
}

#[test]
fn a_public_key_line_that_is_not_one_is_refused() {
    let ed25519 = include_str!("../fixtures/ssh/ed25519.pub").trim_end();
    let ecdsa = include_str!("../fixtures/ssh/ecdsa.pub").trim_end();
    let (ed_type, rest) = ed25519.split_once(' ').unwrap();
    let ed25519_base64 = rest.split_once(' ').unwrap().0;
    let ecdsa_base64 = ecdsa.split(' ').nth(1).unwrap();
    for (line, why) in [
        (String::new(), "empty"),
        (ed_type.to_owned(), "no key"),
        // The type of the line is not that of the key.
        (
            format!("{ed_type} {ecdsa_base64}"),
            "the type of another key",
        ),
        (
            format!("ecdsa-sha2-nistp256 {ed25519_base64}"),
            "the type of another key",
        ),
        // Options before the key, as `authorized_keys` may have.
        (format!("no-pty {ed25519}"), "options"),
        // Base64 that is not, or not as the key's.
        (format!("{ed_type} {}", &ed25519_base64[1..]), "cut base64"),
        (
            format!("{ed_type} {ed25519_base64}="),
            "padding past the key",
        ),
        // The blob of the ECDSA key needs padding, the Ed25519 one none.
        (
            format!("ecdsa-sha2-nistp256 {}", ecdsa_base64.trim_end_matches('=')),
            "no padding",
        ),
        (format!("{ed_type} {ed25519_base64}AAAA"), "a trailing byte"),
        // A comment with a line break, which a file of users can't hold.
        (format!("{ed25519}\nmore"), "a line break"),
        (format!("{ed25519} \u{7}"), "a control character"),
    ] {
        assert!(line.parse::<KeyLine>().is_err(), "{why}: {line:?}");
    }
}

/// `bytes` as an SSH string: its length in four bytes, then itself.
fn string(bytes: &[u8]) -> Vec<u8> {
    let mut out = u32::try_from(bytes.len()).unwrap().to_be_bytes().to_vec();
    out.extend_from_slice(bytes);
    out
}

/// The parts of a signature's envelope, to build one.
struct Envelope {
    magic: Vec<u8>,
    version: u32,
    key: Vec<u8>,
    namespace: Vec<u8>,
    reserved: Vec<u8>,
    hash: Vec<u8>,
    signature: Vec<u8>,
}

impl Envelope {
    /// The envelope of a vector, read part by part.
    fn of(blob: &[u8]) -> Self {
        let mut at = 10;
        let mut next = || {
            let len = u32::from_be_bytes(blob[at..at + 4].try_into().unwrap()) as usize;
            let part = blob[at + 4..at + 4 + len].to_vec();
            at += 4 + len;
            part
        };
        Self {
            magic: blob[..6].to_vec(),
            version: u32::from_be_bytes(blob[6..10].try_into().unwrap()),
            key: next(),
            namespace: next(),
            reserved: next(),
            hash: next(),
            signature: next(),
        }
    }

    fn bytes(&self) -> Vec<u8> {
        let mut out = self.magic.clone();
        out.extend_from_slice(&self.version.to_be_bytes());
        for part in [
            &self.key,
            &self.namespace,
            &self.reserved,
            &self.hash,
            &self.signature,
        ] {
            out.extend(string(part));
        }
        out
    }
}

/// The blob of the vector `name`.
fn blob_of(name: &str) -> Vec<u8> {
    let vector = good().into_iter().find(|v| v.name == name).unwrap();
    dearmor(vector.signature).unwrap()
}

/// A change to an envelope.
type Change = Box<dyn Fn(&mut Envelope)>;

#[test]
fn an_envelope_that_breaks_the_format_is_refused_with_why() {
    let blob = blob_of("ed25519");
    let good = Envelope::of(&blob);
    assert_eq!(good.bytes(), blob);
    let cases: Vec<(&str, Change, &str)> = vec![
        (
            "magic",
            Box::new(|e| e.magic = b"SSHSIH".to_vec()),
            "malformed",
        ),
        ("version", Box::new(|e| e.version = 2), "malformed"),
        ("reserved", Box::new(|e| e.reserved = vec![0]), "malformed"),
        (
            "empty namespace",
            Box::new(|e| e.namespace.clear()),
            "malformed",
        ),
        (
            "hash sha1",
            Box::new(|e| e.hash = b"sha1".to_vec()),
            "unsupported-hash",
        ),
        (
            "hash SHA512",
            Box::new(|e| e.hash = b"SHA512".to_vec()),
            "unsupported-hash",
        ),
        (
            "hash empty",
            Box::new(|e| e.hash.clear()),
            "unsupported-hash",
        ),
        (
            "other namespace",
            Box::new(|e| e.namespace = b"git".to_vec()),
            "wrong-namespace",
        ),
        (
            "a namespace with a NUL",
            Box::new(|e| e.namespace = b"urd-login\0".to_vec()),
            "malformed",
        ),
        ("no key", Box::new(|e| e.key.clear()), "malformed"),
        (
            "no signature",
            Box::new(|e| e.signature.clear()),
            "malformed",
        ),
    ];
    for (why, change, expected) in cases {
        let mut envelope = Envelope::of(&blob);
        change(&mut envelope);
        assert_eq!(
            code(check_blob(&good_vector("ed25519"), &envelope.bytes())),
            expected,
            "{why}"
        );
    }
    // A length past the end, or past what any signature holds.
    let mut huge = blob.clone();
    huge[10..14].copy_from_slice(&u32::MAX.to_be_bytes());
    assert_eq!(code(Signature::from_blob(&huge)), "malformed");
    assert_eq!(code(Signature::from_blob(&vec![0; 64 << 10])), "malformed");
    assert_eq!(
        code(Signature::from_armored(&"A".repeat(64 << 10))),
        "malformed"
    );
}

/// The vector `name`.
fn good_vector(name: &str) -> Vector {
    good().into_iter().find(|v| v.name == name).unwrap()
}

/// An SSH mpint of the 32 bytes `n`, as OpenSSH writes one: no leading zero bytes, but one
/// before a first byte of its high bit set.
fn mpint(n: &[u8]) -> Vec<u8> {
    let start = n.iter().position(|&b| b != 0).unwrap_or(n.len());
    let mut body = n[start..].to_vec();
    if body.first().is_some_and(|&b| b & 0x80 != 0) {
        body.insert(0, 0);
    }
    string(&body)
}

/// The signature blob of an ECDSA signature `(r, s)` of `key_type`, with `extra` after it.
fn ecdsa_signature(key_type: &str, r: &[u8], s: &[u8], extra: &[u8]) -> Vec<u8> {
    let mut inner = mpint(r);
    inner.extend(mpint(s));
    let mut out = string(key_type.as_bytes());
    out.extend(string(&inner));
    out.extend_from_slice(extra);
    out
}

#[test]
fn an_ecdsa_signature_whose_numbers_are_not_written_once_is_refused() {
    let vector = good_vector("ecdsa");
    let blob = blob_of("ecdsa");
    let envelope = Envelope::of(&blob);
    // The signature blob: its type, then the string of the two mpints.
    let mut at = 0;
    let mut next = |bytes: &[u8]| {
        let len = u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
        let part = bytes[at + 4..at + 4 + len].to_vec();
        at += 4 + len;
        part
    };
    let sig = envelope.signature.clone();
    assert_eq!(next(&sig), b"ecdsa-sha2-nistp256");
    let inner = next(&sig);
    let mut at = 0;
    let mut read = || {
        let len = u32::from_be_bytes(inner[at..at + 4].try_into().unwrap()) as usize;
        let part = inner[at + 4..at + 4 + len].to_vec();
        at += 4 + len;
        part
    };
    let (r, s) = (read(), read());
    let pad = |n: &[u8]| {
        let start = n.iter().position(|&b| b != 0).unwrap();
        let mut out = vec![0; 32 - (n.len() - start)];
        out.extend_from_slice(&n[start..]);
        out
    };
    let (r32, s32) = (pad(&r), pad(&s));
    // Written as OpenSSH writes them, it verifies.
    let with = |signature: Vec<u8>| {
        let mut changed = Envelope::of(&blob);
        changed.signature = signature;
        check_blob(&vector, &changed.bytes())
    };
    with(ecdsa_signature("ecdsa-sha2-nistp256", &r32, &s32, &[])).unwrap();
    // A leading zero byte too many, a number without the zero its high bit needs, an empty
    // one, a second string after them.
    let mut padded = string(&[&[0_u8][..], &string_body(&mpint(&r32))].concat());
    padded.extend(mpint(&s32));
    let mut wrong = string(b"ecdsa-sha2-nistp256");
    wrong.extend(string(&padded));
    assert_eq!(code(with(wrong)), "malformed", "a zero too many");
    let mut negative = string(&r32[r32.iter().position(|&b| b != 0).unwrap()..]);
    negative.extend(mpint(&s32));
    let negative_is_negative = r32[r32.iter().position(|&b| b != 0).unwrap()] & 0x80 != 0;
    if negative_is_negative {
        let mut wrong = string(b"ecdsa-sha2-nistp256");
        wrong.extend(string(&negative));
        assert_eq!(code(with(wrong)), "malformed", "a negative number");
    }
    let mut zero = string(&[]);
    zero.extend(mpint(&s32));
    let mut wrong = string(b"ecdsa-sha2-nistp256");
    wrong.extend(string(&zero));
    assert_eq!(code(with(wrong)), "malformed", "zero");
    assert_eq!(
        code(with(ecdsa_signature(
            "ecdsa-sha2-nistp256",
            &r32,
            &s32,
            &[0]
        ))),
        "malformed",
        "a byte after the numbers"
    );
    // The signature of another type than the key's.
    assert_eq!(
        code(with(ecdsa_signature("ssh-ed25519", &r32, &s32, &[]))),
        "malformed"
    );
}

/// The body of an SSH string: without its length.
fn string_body(string: &[u8]) -> Vec<u8> {
    string[4..].to_vec()
}

#[test]
fn an_ecdsa_key_written_compressed_or_off_its_curve_is_refused() {
    let line: KeyLine = include_str!("../fixtures/ssh/ecdsa.pub").parse().unwrap();
    let blob = line.key.blob().to_vec();
    // Its type, its curve, and its point of 65 bytes: 0x04, x and y.
    let point_at = 4 + 19 + 4 + 8 + 4;
    assert_eq!(blob.len(), point_at + 65);
    assert_eq!(blob[point_at], 4);
    let x = &blob[point_at + 1..point_at + 33];
    let y_odd = blob[point_at + 64] & 1;
    let mut compressed = blob[..point_at - 4].to_vec();
    compressed.extend(string(&[&[2 + y_odd][..], x].concat()));
    assert_eq!(code(Key::from_blob(&compressed)), "malformed");
    let mut off = blob.clone();
    off[point_at + 64] ^= 1;
    assert_eq!(code(Key::from_blob(&off)), "malformed");
    let mut curve = blob.clone();
    curve[4 + 19 + 4 + 7] = b'4';
    assert_eq!(code(Key::from_blob(&curve)), "malformed");
}

/// A key of a hardware key of Ed25519, built from `seed`, its application `ssh:`.
fn sk_ed25519_key(seed: [u8; 32]) -> (ed25519_dalek::SigningKey, Vec<u8>) {
    let signing = ed25519_dalek::SigningKey::from_bytes(&seed);
    let mut blob = string(b"sk-ssh-ed25519@openssh.com");
    blob.extend(string(signing.verifying_key().as_bytes()));
    blob.extend(string(b"ssh:"));
    (signing, blob)
}

/// What a hardware key signs: the hash of its application, its flags, its counter, the hash
/// of the message.
fn sk_signed(application: &[u8], flags: u8, counter: u32, message: &[u8]) -> Vec<u8> {
    let mut signed = Sha256::digest(application).to_vec();
    signed.push(flags);
    signed.extend_from_slice(&counter.to_be_bytes());
    signed.extend_from_slice(&Sha256::digest(message));
    signed
}

/// What an `sshsig` signs, for `namespace`, `hash` and `message`.
fn sshsig_signed(namespace: &str, message: &[u8]) -> Vec<u8> {
    let mut signed = b"SSHSIG".to_vec();
    signed.extend(string(namespace.as_bytes()));
    signed.extend(string(&[]));
    signed.extend(string(b"sha512"));
    signed.extend(string(&sha2::Sha512::digest(message)));
    signed
}

/// An `sshsig` envelope of `key`, around `signature`.
fn envelope(key: &[u8], namespace: &str, signature: Vec<u8>) -> Vec<u8> {
    Envelope {
        magic: b"SSHSIG".to_vec(),
        version: 1,
        key: key.to_vec(),
        namespace: namespace.as_bytes().to_vec(),
        reserved: Vec::new(),
        hash: b"sha512".to_vec(),
        signature,
    }
    .bytes()
}

#[test]
fn a_hardware_key_signs_in_only_with_the_users_presence() {
    let (signing, key) = sk_ed25519_key([7; 32]);
    let message = b"urd-login v1\nhost\nada\nchallenge";
    for (flags, expected) in [
        (0x01, None),
        // The user present and verified.
        (0x05, None),
        (0x00, Some(SshError::NoUserPresence)),
        (0x04, Some(SshError::NoUserPresence)),
    ] {
        let counter = 0x0102_0304;
        let signed = sk_signed(b"ssh:", flags, counter, &sshsig_signed(NAMESPACE, message));
        let mut blob = string(b"sk-ssh-ed25519@openssh.com");
        blob.extend(string(&signing.sign(&signed).to_bytes()));
        blob.push(flags);
        blob.extend_from_slice(&counter.to_be_bytes());
        let signature = Signature::from_blob(&envelope(&key, NAMESPACE, blob)).unwrap();
        assert_eq!(signature.key().key_type(), KeyType::SkEd25519);
        assert_eq!(
            signature.verify(NAMESPACE, message).err(),
            expected,
            "flags {flags:#x}"
        );
        // The flags are signed: another value, the signature fails.
        let mut blob = string(b"sk-ssh-ed25519@openssh.com");
        blob.extend(string(&signing.sign(&signed).to_bytes()));
        blob.push(flags ^ 0x01);
        blob.extend_from_slice(&counter.to_be_bytes());
        let signature = Signature::from_blob(&envelope(&key, NAMESPACE, blob)).unwrap();
        assert_eq!(
            signature.verify(NAMESPACE, message),
            Err(SshError::BadSignature)
        );
    }
}

#[test]
fn a_hardware_ecdsa_key_signs_in_only_with_the_users_presence() {
    use p256::ecdsa::signature::Signer as _;
    let signing = p256::ecdsa::SigningKey::from_slice(&[9; 32]).unwrap();
    let point = signing.verifying_key().to_sec1_point(false);
    let mut key = string(b"sk-ecdsa-sha2-nistp256@openssh.com");
    key.extend(string(b"nistp256"));
    key.extend(string(point.as_bytes()));
    key.extend(string(b"ssh:"));
    let message = b"urd-login v1\nhost\nada\nchallenge";
    for (flags, expected) in [(0x01, None), (0x00, Some(SshError::NoUserPresence))] {
        let signed = sk_signed(b"ssh:", flags, 5, &sshsig_signed(NAMESPACE, message));
        let signature: p256::ecdsa::Signature = signing.sign(&signed);
        let (r, s) = signature.split_bytes();
        let mut blob = ecdsa_signature("sk-ecdsa-sha2-nistp256@openssh.com", &r, &s, &[flags]);
        blob.extend_from_slice(&5_u32.to_be_bytes());
        let signature = Signature::from_blob(&envelope(&key, NAMESPACE, blob)).unwrap();
        assert_eq!(signature.verify(NAMESPACE, message).err(), expected);
    }
}

#[test]
fn errors_name_their_code() {
    assert_eq!(SshError::Malformed("x".to_owned()).code(), "malformed");
    assert_eq!(
        SshError::UnsupportedKey("ssh-rsa".to_owned()).code(),
        "unsupported-key"
    );
    assert_eq!(
        SshError::UnsupportedHash("sha1".to_owned()).code(),
        "unsupported-hash"
    );
    assert_eq!(SshError::BadSignature.code(), "bad-signature");
    assert_eq!(SshError::NoUserPresence.code(), "no-user-presence");
    assert_eq!(
        SshError::WrongNamespace {
            found: "a".to_owned(),
            expected: "b".to_owned()
        }
        .code(),
        "wrong-namespace"
    );
    // Base64 of the standard alphabet with its padding, as ssh-keygen writes it.
    assert_eq!(STANDARD.encode(b"ab"), "YWI=");
}
