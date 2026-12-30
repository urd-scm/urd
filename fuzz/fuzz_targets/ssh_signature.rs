//! SSH signatures and public keys from untrusted bytes: what a server reads from anyone who
//! signs in, before any token.
//!
//! Reading them, as a blob, as armored text or as a line of a public key, must never panic.
//! What reads has one form: a signature's blob, armored as `ssh-keygen` armors it, reads
//! back to the same signature, and its key's blob to the same key; a key, written as a line,
//! reads back to itself, its comment with it. A check never panics, and refuses a namespace
//! that is not the signature's.

#![no_main]

use libfuzzer_sys::fuzz_target;
use urd_auth::ssh::{Key, KeyLine, Signature, armor, dearmor};

fuzz_target!(|bytes: &[u8]| {
    check_blob(bytes);
    if let Ok(text) = std::str::from_utf8(bytes) {
        check_text(text);
    }
});

fn check_blob(bytes: &[u8]) {
    if let Ok(signature) = Signature::from_blob(bytes) {
        let text = armor(bytes);
        assert_eq!(dearmor(&text).as_deref(), Ok(bytes));
        assert_eq!(Signature::from_armored(&text).as_ref(), Ok(&signature));
        let key = signature.key();
        assert_eq!(Key::from_blob(key.blob()).as_ref(), Ok(key));
        let _ = signature.verify(signature.namespace(), b"a message");
        // A namespace holds no space: this one is never the signature's.
        assert_eq!(
            signature
                .verify("not its namespace", b"a message")
                .map_err(|error| error.code()),
            Err("wrong-namespace")
        );
    }
    if let Ok(key) = Key::from_blob(bytes) {
        assert_eq!(key.blob(), bytes);
        assert_eq!(key.to_string().parse::<Key>().as_ref(), Ok(&key));
        assert!(key.fingerprint().starts_with("SHA256:"));
    }
}

fn check_text(text: &str) {
    if let Ok(blob) = dearmor(text) {
        if let Ok(signature) = Signature::from_blob(&blob) {
            assert_eq!(Signature::from_armored(text).as_ref(), Ok(&signature));
        }
    }
    if let Ok(line) = text.parse::<KeyLine>() {
        let again: KeyLine = line.to_string().parse().expect("a line written reads");
        assert_eq!(again, line);
        assert!(!line.comment.chars().any(char::is_control));
    }
}
