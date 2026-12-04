//! Properties of paths, checked on generated values.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use proptest::collection::vec;
use proptest::prelude::*;
use urd_types::path::{Name, RepoPath};

/// Names from a small alphabet, so generated paths often share prefixes and nest, plus
/// arbitrary Unicode names.
fn name() -> impl Strategy<Value = Name> {
    prop_oneof![
        3 => "[ab.\\-]{1,3}",
        1 => "[^/\\x00]{1,8}",
    ]
    .prop_filter_map("not a valid name", |s| Name::new(s).ok())
}

fn path() -> impl Strategy<Value = RepoPath> {
    vec(name(), 1..4).prop_map(|names| {
        let mut names = names.into_iter();
        let first = RepoPath::from(names.next().unwrap());
        names.fold(first, |path, name| path.join(&name).unwrap())
    })
}

proptest! {
    #[test]
    fn paths_order_component_by_component(a in path(), b in path()) {
        prop_assert_eq!(a.cmp(&b), a.components().cmp(b.components()));
        prop_assert_eq!(a == b, a.as_str() == b.as_str());
    }

    #[test]
    fn paths_parse_back(p in path()) {
        prop_assert_eq!(p.as_str().parse::<RepoPath>().unwrap(), p.clone());
        if let Some(parent) = p.parent() {
            let name = Name::new(p.name()).unwrap();
            prop_assert_eq!(parent.join(&name).unwrap(), p);
        }
    }

    #[test]
    fn path_validation_never_panics(s in any::<String>()) {
        if let Ok(p) = RepoPath::new(s.as_str()) {
            prop_assert_eq!(p.as_str(), s.as_str());
            prop_assert!(p.components().all(|c| Name::new(c).is_ok()));
        }
    }
}
