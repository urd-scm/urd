//! Specification of `urd_types::path`.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::collections::BTreeSet;

use urd_types::path::{MAX_NAME_LEN, MAX_PATH_LEN, Name, PathError, RepoPath};

fn path(s: &str) -> RepoPath {
    RepoPath::new(s).unwrap()
}

fn name(s: &str) -> Name {
    Name::new(s).unwrap()
}

#[test]
fn accepts_relative_slash_separated_utf8_paths() {
    for s in [
        "a",
        "a/b",
        "src/main.rs",
        ".gitignore",
        "a/.b/c..d/...",
        "dir with spaces/é/日本語",
        "a\\b", // a backslash is an ordinary byte; portability policy is checked elsewhere
    ] {
        assert_eq!(RepoPath::new(s).unwrap().as_str(), s);
        assert_eq!(s.parse::<RepoPath>().unwrap().as_str(), s);
        assert_eq!(RepoPath::new(s).unwrap().into_string(), s);
    }
}

#[test]
fn rejects_malformed_paths() {
    let cases = [
        ("", PathError::Empty),
        ("/", PathError::EmptyName { position: 0 }),
        ("/a", PathError::EmptyName { position: 0 }),
        ("a/", PathError::EmptyName { position: 2 }),
        ("a//b", PathError::EmptyName { position: 2 }),
        (".", PathError::DotName { position: 0 }),
        ("..", PathError::DotName { position: 0 }),
        ("a/./b", PathError::DotName { position: 2 }),
        ("a/b/..", PathError::DotName { position: 4 }),
        ("a\0", PathError::Nul { position: 1 }),
        ("ab/c\0d", PathError::Nul { position: 4 }),
        // Components are checked left to right.
        ("./a\0", PathError::DotName { position: 0 }),
    ];
    for (s, error) in cases {
        assert_eq!(RepoPath::new(s), Err(error), "{s:?}");
    }
}

#[test]
fn enforces_length_limits_in_bytes() {
    let longest_name = "x".repeat(MAX_NAME_LEN);
    assert!(RepoPath::new(longest_name.as_str()).is_ok());
    assert_eq!(
        RepoPath::new(format!("a/{longest_name}x")),
        Err(PathError::NameTooLong {
            position: 2,
            len: MAX_NAME_LEN + 1
        })
    );
    // 128 two-byte characters: 128 chars, 256 bytes.
    assert_eq!(
        Name::new("é".repeat(128)),
        Err(PathError::NameTooLong {
            position: 0,
            len: 256
        })
    );

    // 15 components of 255 bytes, then 254 and 1, with 16 separators: exactly MAX_PATH_LEN.
    let fifteen = vec![longest_name.as_str(); 15].join("/");
    let mut longest_path = format!("{fifteen}/{}/z", "y".repeat(254));
    assert_eq!(longest_path.len(), MAX_PATH_LEN);
    assert!(RepoPath::new(longest_path.as_str()).is_ok());
    longest_path.push('z');
    assert_eq!(
        RepoPath::new(longest_path),
        Err(PathError::TooLong {
            len: MAX_PATH_LEN + 1
        })
    );
}

#[test]
fn names_are_single_components() {
    assert_eq!(name("main.rs").as_str(), "main.rs");
    assert_eq!(Name::new(""), Err(PathError::Empty));
    assert_eq!(Name::new("a/b"), Err(PathError::Slash { position: 1 }));
    assert_eq!(Name::new("."), Err(PathError::DotName { position: 0 }));
    assert_eq!(Name::new(".."), Err(PathError::DotName { position: 0 }));
    assert_eq!(Name::new("a\0"), Err(PathError::Nul { position: 1 }));
    assert_eq!(RepoPath::from(name("x")), path("x"));
}

#[test]
fn components_parent_and_name() {
    let p = path("src/bin/urd.rs");
    assert_eq!(p.components().collect::<Vec<_>>(), ["src", "bin", "urd.rs"]);
    assert_eq!(p.name(), "urd.rs");
    assert_eq!(p.parent(), Some(path("src/bin")));
    assert_eq!(path("src/bin").parent(), Some(path("src")));
    assert_eq!(path("src").parent(), None, "the parent is the root");
    assert_eq!(path("src").name(), "src");
}

#[test]
fn join_appends_a_name_within_the_limits() {
    assert_eq!(path("a/b").join(&name("c")), Ok(path("a/b/c")));

    let long = vec!["x".repeat(MAX_NAME_LEN); 16].join("/");
    assert_eq!(
        path(&long).join(&name("yz")),
        Err(PathError::TooLong {
            len: MAX_PATH_LEN + 2
        })
    );
}

#[test]
fn ancestry_is_by_whole_components() {
    assert!(path("a").is_ancestor_of(&path("a/b")));
    assert!(path("a").is_ancestor_of(&path("a/b/c")));
    assert!(path("a/b").is_ancestor_of(&path("a/b/c")));
    assert!(!path("a").is_ancestor_of(&path("a")), "strict");
    assert!(!path("a").is_ancestor_of(&path("ab")));
    assert!(!path("a").is_ancestor_of(&path("ab/c")));
    assert!(!path("a/b").is_ancestor_of(&path("a")));
}

#[test]
fn paths_sort_component_by_component() {
    // Bytewise, "a.b" < "a/b" because '.' < '/'. Component by component, "a" < "a.b", so
    // everything under "a/" sorts before "a.b": the order of a depth-first walk of a tree.
    let mut sorted = vec![
        path("a.b"),
        path("a/b"),
        path("a"),
        path("a0"),
        path("a/b/c"),
        path("a/a"),
        path("B"),
        path("a-"),
    ];
    sorted.sort();
    assert_eq!(
        sorted,
        ["B", "a", "a/a", "a/b", "a/b/c", "a-", "a.b", "a0"].map(path)
    );

    // Names sort bytewise, like the entries of a tree.
    let names: BTreeSet<Name> = ["b", "a.b", "a", "B", "a0"].into_iter().map(name).collect();
    assert_eq!(
        names.iter().map(Name::as_str).collect::<Vec<_>>(),
        ["B", "a", "a.b", "a0", "b"]
    );
    assert!(names.contains("a.b"), "names can be looked up by &str");
}

#[test]
fn display_and_debug() {
    assert_eq!(path("a/b").to_string(), "a/b");
    assert_eq!(format!("{:?}", path("a/b")), "RepoPath(\"a/b\")");
    assert_eq!(name("a").to_string(), "a");
    assert_eq!(format!("{:?}", name("a")), "Name(\"a\")");
}
