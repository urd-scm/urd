//! Paths and names from untrusted text.
//!
//! `RepoPath::new` and `Name::new` must never panic, and must accept exactly the text the
//! path rules allow, restated plainly below (which covers the length limits). An accepted
//! path is its components joined with `/`, and its `parent` and `name` agree with them. An
//! error points at a real problem, after components that are all valid. Two paths order
//! like their lists of components: that is what lets file changes and trees be merged in one
//! pass.
//!
//! The input is UTF-8 text holding one or two candidates, split at the first NUL. No path or
//! name may contain NUL, so the split never hides a valid candidate; the second candidate
//! may still contain NULs, which must be rejected.

#![no_main]

use libfuzzer_sys::fuzz_target;
use urd_types::path::{MAX_NAME_LEN, MAX_PATH_LEN, Name, PathError, RepoPath};

fuzz_target!(|bytes: &[u8]| {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return;
    };
    let (first, second) = match text.split_once('\0') {
        Some((first, second)) => (first, Some(second)),
        None => (text, None),
    };
    check_name(first);
    let a = check_path(first);
    if let Some(second) = second {
        check_name(second);
        let b = check_path(second);
        if let (Some(a), Some(b)) = (a, b) {
            check_pair(&a, &b);
            check_pair(&b, &a);
        }
    }
});

/// The rules of one component of a path.
fn valid_component(component: &str) -> bool {
    !component.is_empty()
        && component.len() <= MAX_NAME_LEN
        && !component.contains('\0')
        && component != "."
        && component != ".."
}

fn check_path(text: &str) -> Option<RepoPath> {
    let valid =
        !text.is_empty() && text.len() <= MAX_PATH_LEN && text.split('/').all(valid_component);
    let path = match RepoPath::new(text) {
        Ok(path) => path,
        Err(error) => {
            assert!(!valid, "{text:?} is a valid path, but: {error}");
            check_error(text, error);
            return None;
        }
    };
    assert!(valid, "{text:?} is not a valid path, but is accepted");
    assert_eq!(path.as_str(), text);
    assert_eq!(text.parse::<RepoPath>().as_ref(), Ok(&path));

    let components: Vec<&str> = path.components().collect();
    assert_eq!(components.join("/"), text);
    assert!(path.components().rev().eq(components.iter().rev().copied()));
    for &component in &components {
        assert_eq!(
            Name::new(component).map(Name::into_string).as_deref(),
            Ok(component)
        );
    }

    let (&name, ancestors) = components.split_last().expect("a path has a component");
    assert_eq!(path.name(), name);
    match path.parent() {
        None => assert!(ancestors.is_empty(), "{path:?} has no parent"),
        Some(parent) => {
            assert!(parent.components().eq(ancestors.iter().copied()));
            assert!(parent.is_ancestor_of(&path));
            assert!(parent < path);
            let name = Name::new(name).expect("a component is a name");
            assert_eq!(parent.join(&name).as_ref(), Ok(&path));
        }
    }
    Some(path)
}

fn check_name(text: &str) {
    let valid = !text.contains('/') && valid_component(text);
    let name = match Name::new(text) {
        Ok(name) => name,
        Err(error) => {
            assert!(!valid, "{text:?} is a valid name, but: {error}");
            check_error(text, error);
            return;
        }
    };
    assert!(valid, "{text:?} is not a valid name, but is accepted");
    assert_eq!(name.as_str(), text);
    assert_eq!(text.parse::<Name>().as_ref(), Ok(&name));
    // A name is a path of one component.
    assert_eq!(RepoPath::new(text), Ok(RepoPath::from(name)));
}

/// Checks that `error` points at a real problem of `text`, and that every component before
/// it is valid: components are checked from left to right.
fn check_error(text: &str, error: PathError) {
    let start = match error {
        PathError::Empty => {
            assert!(text.is_empty(), "{error:?} for {text:?}");
            return;
        }
        PathError::TooLong { len } => {
            assert!(
                len == text.len() && len > MAX_PATH_LEN,
                "{error:?} for {text:?}"
            );
            return;
        }
        PathError::Slash { position } => {
            assert_eq!(text.find('/'), Some(position), "{error:?} for {text:?}");
            return;
        }
        PathError::EmptyName { position } => {
            assert_eq!(component_at(text, position), "", "{error:?} for {text:?}");
            position
        }
        PathError::DotName { position } => {
            let component = component_at(text, position);
            assert!(
                component == "." || component == "..",
                "{error:?} for {text:?}"
            );
            position
        }
        PathError::NameTooLong { position, len } => {
            assert!(len > MAX_NAME_LEN, "{error:?} for {text:?}");
            assert_eq!(
                component_at(text, position).len(),
                len,
                "{error:?} for {text:?}"
            );
            position
        }
        PathError::Nul { position } => {
            assert_eq!(
                text.as_bytes().get(position),
                Some(&0),
                "{error:?} for {text:?}"
            );
            text[..position].rfind('/').map_or(0, |slash| slash + 1)
        }
    };
    if let Some(before) = text[..start].strip_suffix('/') {
        assert!(
            before.split('/').all(valid_component),
            "{error:?} for {text:?}, after an invalid component"
        );
    }
}

/// The component of `text` that starts at byte `position`.
fn component_at(text: &str, position: usize) -> &str {
    assert!(
        position <= text.len() && (position == 0 || text.as_bytes()[position - 1] == b'/'),
        "no component of {text:?} starts at {position}"
    );
    text[position..].split('/').next().unwrap_or_default()
}

fn check_pair(a: &RepoPath, b: &RepoPath) {
    assert_eq!(a.cmp(b), a.components().cmp(b.components()), "{a:?}, {b:?}");
    assert_eq!(a == b, a.as_str() == b.as_str(), "{a:?}, {b:?}");
    assert_eq!(a.is_ancestor_of(b), strictly_inside(b, a), "{a:?}, {b:?}");

    // `join` builds a path without validating it: it must still be a valid one.
    if let Ok(name) = Name::new(b.as_str()) {
        let len = a.as_str().len() + 1 + name.as_str().len();
        match a.join(&name) {
            Ok(joined) => {
                assert!(len <= MAX_PATH_LEN, "{a:?} joined with {name:?}");
                assert_eq!(RepoPath::new(joined.as_str()).as_ref(), Ok(&joined));
                assert_eq!(joined.parent().as_ref(), Some(a));
                assert_eq!(joined.name(), name.as_str());
            }
            Err(error) => assert!(
                len > MAX_PATH_LEN && error == PathError::TooLong { len },
                "{a:?} joined with {name:?}: {error:?}"
            ),
        }
    }
}

/// Whether the components of `inner` start with all those of `outer`, and go on.
fn strictly_inside(inner: &RepoPath, outer: &RepoPath) -> bool {
    let mut inner = inner.components();
    outer.components().all(|c| inner.next() == Some(c)) && inner.next().is_some()
}
