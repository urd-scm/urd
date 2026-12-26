//! What a mount shows past its core: `.urd` at its top, folders left out, and long listings
//! read in many answers.

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;

use urd_node::mount::ServeOptions;
use urd_types::path::RepoPath;
use urd_vfs::MemSource;

use crate::support::{BaseItem, Place, Scratch, build, can_mount, one_at_a_time, runtime};

fn file(data: &[u8]) -> BaseItem {
    BaseItem::File {
        exec: false,
        data: data.to_vec(),
    }
}

fn names(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[test]
fn the_top_shows_urd_read_only_and_leaves_out_the_hidden_folders() {
    if !can_mount() {
        return;
    }
    let _one = one_at_a_time();
    let scratch = Scratch::new("shown");
    let source = MemSource::new();
    let kept = BTreeMap::from([
        (".urd".to_owned(), BaseItem::Dir),
        (".urd/stale".to_owned(), file(b"of the base")),
        ("app".to_owned(), BaseItem::Dir),
        ("app/main.rs".to_owned(), file(b"fn main() {}")),
        ("app/secret".to_owned(), BaseItem::Dir),
        ("app/secret/key".to_owned(), file(b"k")),
        ("vault".to_owned(), BaseItem::Dir),
        ("vault/a".to_owned(), file(b"a")),
    ]);
    let base = build(&source, &kept);
    let place = Place::new(&scratch.path("state"), source, base);
    let top = scratch.path("mount");
    let rt = runtime();
    let options = ServeOptions {
        urd: Some(b"{\"schema\":\"test\"}\n".to_vec()),
        hidden: vec![
            RepoPath::new("vault").unwrap(),
            RepoPath::new("app/secret").unwrap(),
            RepoPath::new("not/there").unwrap(),
        ],
        ..ServeOptions::default()
    };
    let served = rt.block_on(place.serve(&top, options));

    assert_eq!(names(&top), [".urd", "app"]);
    assert_eq!(names(&top.join("app")), ["main.rs"]);
    assert_eq!(names(&top.join(".urd")), ["mount"]);
    let urd = top.join(".urd/mount");
    assert_eq!(fs::read(&urd).unwrap(), b"{\"schema\":\"test\"}\n");
    let meta = fs::metadata(&urd).unwrap();
    assert!(meta.permissions().readonly());
    assert_eq!(meta.len(), 18);

    // `.urd` can't be changed, moved or removed, nor hidden by another entry.
    assert_eq!(
        fs::write(&urd, b"x").unwrap_err().kind(),
        ErrorKind::PermissionDenied
    );
    assert!(fs::write(top.join(".urd/other"), b"x").is_err());
    assert!(fs::remove_file(&urd).is_err());
    assert!(fs::remove_dir_all(top.join(".urd")).is_err());
    assert!(fs::rename(top.join(".urd"), top.join("moved")).is_err());
    assert_eq!(
        fs::create_dir(top.join(".urd")).unwrap_err().kind(),
        ErrorKind::AlreadyExists
    );
    assert!(fs::rename(top.join("app/main.rs"), top.join(".urd")).is_err());
    assert!(top.join(".urd/mount").exists());

    // A folder left out is not there, and nothing can be made in its place.
    for hidden in ["vault", "app/secret"] {
        let at = top.join(hidden);
        assert_eq!(fs::metadata(&at).unwrap_err().kind(), ErrorKind::NotFound);
        assert!(fs::create_dir(&at).is_err(), "{hidden}");
        assert!(fs::write(&at, b"x").is_err(), "{hidden}");
        assert!(
            fs::rename(top.join("app/main.rs"), &at).is_err(),
            "{hidden}"
        );
        assert_eq!(
            fs::remove_dir_all(&at).unwrap_err().kind(),
            ErrorKind::NotFound
        );
    }
    assert!(top.join("app/main.rs").exists());
    let status = rt.block_on(served.vfs().status()).unwrap();
    assert!(status.changes.is_empty(), "{:?}", status.changes);
    rt.block_on(served.unmount()).unwrap();
}

#[test]
fn a_long_listing_is_read_whole_in_many_answers() {
    if !can_mount() {
        return;
    }
    let _one = one_at_a_time();
    let scratch = Scratch::new("long");
    let source = MemSource::new();
    let mut kept = BTreeMap::from([("many".to_owned(), BaseItem::Dir)]);
    let mut want = Vec::new();
    for index in 0..3000 {
        // Long names: few fit in an answer.
        let name = format!("file-with-a-rather-long-name-to-fill-the-answers-{index:05}");
        kept.insert(format!("many/{name}"), file(&[index as u8]));
        want.push(name);
    }
    for index in 0..40 {
        let name = format!("top-{index:02}");
        kept.insert(name.clone(), file(b"t"));
    }
    let base = build(&source, &kept);
    let place = Place::new(&scratch.path("state"), source, base);
    let top = scratch.path("mount");
    let rt = runtime();
    let served = rt.block_on(place.serve(
        &top,
        ServeOptions {
            urd: Some(b"{}".to_vec()),
            ..ServeOptions::default()
        },
    ));
    want.sort();
    assert_eq!(names(&top.join("many")), want);
    // Again, from what the kernel kept, and with the entries' attributes.
    for entry in fs::read_dir(top.join("many")).unwrap() {
        let entry = entry.unwrap();
        assert_eq!(entry.metadata().unwrap().len(), 1);
    }
    let mut at_top = names(&top);
    assert_eq!(at_top.remove(0), ".urd");
    assert_eq!(at_top.remove(0), "many");
    assert_eq!(at_top.len(), 40);
    rt.block_on(served.unmount()).unwrap();
}
