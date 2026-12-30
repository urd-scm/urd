//! What goes wrong is an error that says what happened, never a hang or a panic; and after
//! an error, a new reader works.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "the tests make repositories with git, on a real disk"
)]

use crate::support;

use std::fs;

use support::{RefFormat, Rng, Scratch, history};
use urd_git::oid::{Kind, Oid, oid};
use urd_import::error::Error;
use urd_import::git::GitRepository;
use urd_import::source::{ObjectReader, Repository};

#[test]
fn git_not_found_names_the_program() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let repo = scratch.init_bare("r.git", RefFormat::Files);
    match GitRepository::open_with("urd-no-such-git-program", &repo) {
        Err(Error::GitNotFound { program }) => assert_eq!(program, "urd-no-such-git-program"),
        other => panic!("{other:?}"),
    }
    let missing = scratch.path("no-such-dir").join("git");
    match GitRepository::open_with(&missing, &repo) {
        Err(Error::GitNotFound { program }) => assert_eq!(program, missing.as_os_str()),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_path_that_is_not_a_repository() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let empty = scratch.path("empty");
    fs::create_dir(&empty).unwrap();
    let file = scratch.path("file");
    fs::write(&file, b"not a repository\n").unwrap();
    // A directory inside a working directory: a repository is opened at its top only.
    let work = scratch.path("work");
    let output = scratch
        .git()
        .args(["init", "-q"])
        .arg(&work)
        .output()
        .unwrap();
    assert!(output.status.success());
    let inside = work.join("sub");
    fs::create_dir(&inside).unwrap();
    for path in [empty, scratch.path("missing"), file, inside] {
        match GitRepository::open(&path) {
            Err(Error::NotARepository {
                path: said,
                message,
            }) => {
                assert_eq!(said, path);
                assert!(!message.is_empty(), "{}", path.display());
            }
            other => panic!("{}: {other:?}", path.display()),
        }
    }
}

#[test]
fn a_working_directory_opens_at_its_top_and_at_its_git_directory() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let work = scratch.path("work");
    let output = scratch
        .git()
        .args(["init", "-q"])
        .arg(&work)
        .output()
        .unwrap();
    assert!(output.status.success());
    let dot_git = work.join(".git");
    scratch.write_objects(&dot_git, &history(5, false).objects);
    let top = GitRepository::open(&work).unwrap();
    let inner = GitRepository::open(&dot_git).unwrap();
    assert_eq!(top.git_dir(), inner.git_dir());
    let blob = history(5, false).objects[0].clone();
    let id = oid(blob.0, &blob.1).unwrap();
    for source in [top, inner] {
        let object = source
            .reader()
            .unwrap()
            .read(id, u64::MAX)
            .unwrap()
            .unwrap();
        assert_eq!(object.bytes.unwrap(), blob.1);
    }
}

#[test]
fn a_repository_of_sha256_ids_or_a_shallow_one_is_not_read() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let repo = scratch.path("sha256.git");
    let output = scratch
        .git()
        .args(["init", "-q", "--bare", "--object-format=sha256"])
        .arg(&repo)
        .output()
        .unwrap();
    assert!(output.status.success());
    match GitRepository::open(&repo) {
        Err(Error::Unsupported { path, what }) => {
            assert_eq!(path, repo);
            assert!(what.contains("sha256"), "{what}");
        }
        other => panic!("{other:?}"),
    }

    let repo = scratch.init_bare("shallow.git", RefFormat::Files);
    let history = history(6, false);
    scratch.write_objects(&repo, &history.objects);
    fs::write(repo.join("shallow"), format!("{}\n", history.commits[0])).unwrap();
    match GitRepository::open(&repo) {
        Err(Error::Unsupported { path, what }) => {
            assert_eq!(path, repo);
            assert!(what.contains("shallow"), "{what}");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_repository_with_grafts_is_not_read() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    // Git walks a commit with the parents its grafts give it, not those it holds, whatever
    // replace references are told: such a history would not import as it is.
    let history = history(9, false);
    let child = history
        .commits
        .iter()
        .copied()
        .find(|&id| !parents_held(&history, id).is_empty())
        .unwrap();
    for working in [false, true] {
        let (top, git_dir) = if working {
            let work = scratch.path("work");
            let output = scratch
                .git()
                .args(["init", "-q"])
                .arg(&work)
                .output()
                .unwrap();
            assert!(output.status.success());
            (work.clone(), work.join(".git"))
        } else {
            let repo = scratch.init_bare("grafted.git", RefFormat::Files);
            (repo.clone(), repo)
        };
        scratch.write_objects(&git_dir, &history.objects);
        assert!(GitRepository::open(&top).is_ok());
        fs::create_dir_all(git_dir.join("info")).unwrap();
        fs::write(git_dir.join("info").join("grafts"), format!("{child}\n")).unwrap();
        match GitRepository::open(&top) {
            Err(Error::Unsupported { path, what }) => {
                assert_eq!(path, top);
                assert!(what.contains("grafts"), "{what}");
            }
            other => panic!("{other:?}"),
        }
    }
}

/// The parents of the commit `id` of `history`, as its bytes give them.
fn parents_held(history: &support::History, id: Oid) -> Vec<Oid> {
    let (_, bytes) = history
        .objects
        .iter()
        .find(|(kind, bytes)| *kind == Kind::Commit && oid(*kind, bytes).unwrap() == id)
        .unwrap();
    urd_git::commit::Commit::parse(bytes)
        .unwrap()
        .parents()
        .to_vec()
}

/// A blob of `len` bytes that zlib can't shrink.
fn incompressible(seed: u64, len: usize) -> Vec<u8> {
    let mut rng = Rng::new(seed);
    (0..len).map(|_| rng.next().to_le_bytes()[0]).collect()
}

#[test]
fn git_ending_in_the_middle_of_an_answer_is_an_error_and_a_new_reader_works() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let repo = scratch.init_bare("r.git", RefFormat::Files);
    let big = incompressible(1, 200_000);
    let small = b"small\n".to_vec();
    scratch.write_objects(
        &repo,
        &[(Kind::Blob, big.clone()), (Kind::Blob, small.clone())],
    );
    let big_id = oid(Kind::Blob, &big).unwrap();
    let small_id = oid(Kind::Blob, &small).unwrap();
    // Git streams a blob over this size: it writes the header of the answer, then the bytes
    // as it inflates them, and dies where the file ends.
    scratch.ok_in(&repo, &["config", "core.bigFileThreshold", "1k"], b"");
    let loose = support::loose(&repo, big_id);
    let whole = fs::read(&loose).unwrap();
    let mut permissions = fs::metadata(&loose).unwrap().permissions();
    #[allow(
        clippy::permissions_set_readonly_false,
        reason = "a test file, made writable to cut it"
    )]
    permissions.set_readonly(false);
    fs::set_permissions(&loose, permissions).unwrap();
    fs::write(&loose, &whole[..whole.len() / 2]).unwrap();

    // Git itself starts the answer and stops in its middle.
    let output = scratch.run_in(
        &repo,
        &["cat-file", "--batch"],
        format!("{big_id}\n").as_bytes(),
    );
    let header = format!("{big_id} blob {}\n", big.len());
    assert!(output.stdout.starts_with(header.as_bytes()), "{output:?}");
    assert!(output.stdout.len() < header.len() + big.len());

    let source = GitRepository::open(&repo).unwrap();
    let mut reader = source.reader().unwrap();
    match reader.read(big_id, u64::MAX) {
        Err(Error::Cut {
            command, message, ..
        }) => {
            assert_eq!(command, "cat-file");
            assert_ne!(message, "");
        }
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        reader.read(small_id, u64::MAX),
        Err(Error::Stopped)
    ));
    let mut again = source.reader().unwrap();
    assert_eq!(
        again
            .read(small_id, u64::MAX)
            .unwrap()
            .unwrap()
            .bytes
            .unwrap(),
        small
    );
}

#[cfg(unix)]
#[test]
fn git_killed_while_it_answers_is_an_error_and_a_new_reader_works() {
    use rustix::process::{Pid, Signal, kill_process};

    let Some(scratch) = Scratch::new() else {
        return;
    };
    let repo = scratch.init_bare("r.git", RefFormat::Files);
    let blobs: Vec<Vec<u8>> = (0..3).map(|seed| incompressible(seed, 3 << 20)).collect();
    let objects: Vec<(Kind, Vec<u8>)> = blobs.iter().map(|b| (Kind::Blob, b.clone())).collect();
    scratch.write_objects(&repo, &objects);
    let ids: Vec<Oid> = blobs.iter().map(|b| oid(Kind::Blob, b).unwrap()).collect();
    let source = GitRepository::open(&repo).unwrap();
    let mut reader = source.reader().unwrap();
    let pid = Pid::from_raw(i32::try_from(reader.process_id()).unwrap()).unwrap();
    let mut answers = reader.read_many(ids.clone(), u64::MAX);
    // The first answer is read; git is writing the next ones, which the pipe can't hold.
    assert!(answers.next().unwrap().is_ok());
    kill_process(pid, Signal::KILL).unwrap();
    match answers.next() {
        Some(Err(Error::Cut {
            command, status, ..
        })) => {
            assert_eq!(command, "cat-file");
            assert!(!status.success());
        }
        other => panic!("{other:?}"),
    }
    assert!(answers.next().is_none());
    drop(answers);
    assert!(matches!(reader.read(ids[0], u64::MAX), Err(Error::Stopped)));
    let mut again = source.reader().unwrap();
    assert_eq!(
        again
            .read(ids[2], u64::MAX)
            .unwrap()
            .unwrap()
            .bytes
            .unwrap(),
        blobs[2]
    );
}

#[cfg(unix)]
#[test]
fn an_answer_that_does_not_read_is_an_error() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let id = oid(Kind::Blob, b"hello\n").unwrap();
    let cases = [
        // Not an answer at all.
        (
            "read line; printf 'not an answer\\n'; cat >/dev/null",
            "BadAnswer",
        ),
        // The answer for another id.
        (
            "read line; printf '0000000000000000000000000000000000000001 blob 6\\nhello\\n\\n'; cat >/dev/null",
            "BadAnswer",
        ),
        // A kind that is not one.
        (
            &*format!("read line; printf '{id} bolb 6\\nhello\\n\\n'; cat >/dev/null"),
            "BadAnswer",
        ),
        // A size that is not a number.
        (
            &*format!("read line; printf '{id} blob six\\nhello\\n\\n'; cat >/dev/null"),
            "BadAnswer",
        ),
        // No line feed after the bytes.
        (
            &*format!("read line; printf '{id} blob 6\\nhello\\nX'; cat >/dev/null"),
            "BadAnswer",
        ),
        // Fewer bytes than said, then the end.
        (
            &*format!("read line; printf '{id} blob 60\\nhello\\n'"),
            "Cut",
        ),
        // Nothing, then the end.
        ("exit 3", "Cut"),
    ];
    for (script, expected) in cases {
        let program = support::fake_git(&scratch, "fake-git", &scratch.dir, script);
        let source = GitRepository::open_with(&program, scratch.path("anywhere")).unwrap();
        let mut reader = source.reader().unwrap();
        let result = reader.read(id, u64::MAX);
        let found = match &result {
            Err(Error::BadAnswer { command, .. }) => {
                assert_eq!(*command, "cat-file");
                "BadAnswer"
            }
            Err(Error::Cut { command, .. }) => {
                assert_eq!(*command, "cat-file");
                "Cut"
            }
            _ => "something else",
        };
        assert_eq!(found, expected, "{script}: {result:?}");
        assert!(
            matches!(reader.read(id, u64::MAX), Err(Error::Stopped)),
            "{script}"
        );
    }
}

/// What git says last is what a failure keeps of its errors, however much it said before:
/// the end of a long message, not its start.
#[cfg(unix)]
#[test]
fn a_failure_keeps_the_last_words_of_git() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let repo = scratch.init_bare("r.git", RefFormat::Files);
    let tree = b"".to_vec();
    let tree_id = oid(Kind::Tree, &tree).unwrap();
    let root =
        format!("tree {tree_id}\nauthor A <a@x> 1 +0000\ncommitter A <a@x> 1 +0000\n\nroot\n")
            .into_bytes();
    let root_id = oid(Kind::Commit, &root).unwrap();
    scratch.write_objects(&repo, &[(Kind::Tree, tree), (Kind::Commit, root)]);
    // A walk that says some 30 KB of warnings, then why it fails.
    let program = support::script(
        &scratch,
        "talkative-git",
        "#!/bin/sh\n\
         for word in \"$@\"; do\n\
           if [ \"$word\" = rev-list ]; then\n\
             cat >/dev/null\n\
             i=0\n\
             while [ $i -lt 400 ]; do\n\
               echo \"warning: line $i of the many that come before the reason\" >&2\n\
               i=$((i + 1))\n\
             done\n\
             echo 'fatal: the last words' >&2\n\
             exit 128\n\
           fi\n\
         done\n\
         exec git \"$@\"\n",
    );
    let git = GitRepository::open_with(&program, &repo).unwrap();
    let result: Result<Vec<_>, _> = git.commits(&[root_id], &[]).unwrap().collect();
    match result {
        Err(Error::Failed {
            command, message, ..
        }) => {
            assert_eq!(command, "rev-list");
            let end = &message[message.len().saturating_sub(100)..];
            assert!(
                message.ends_with("fatal: the last words"),
                "{} bytes kept, ending {end:?}",
                message.len()
            );
            assert!(message.len() <= 8 << 10, "{} bytes kept", message.len());
        }
        other => panic!("{other:?}"),
    }
}

#[cfg(unix)]
#[test]
fn a_repository_git_refuses_says_what_git_said() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let repo = scratch.init_bare("r.git", RefFormat::Files);
    // Git's own tests make it see a repository as another user's with this variable: the
    // reader removes every variable of git's, so a program in front of git sets it.
    let program = support::script(
        &scratch,
        "other-owner-git",
        "#!/bin/sh\nGIT_TEST_ASSUME_DIFFERENT_OWNER=1 exec git \"$@\"\n",
    );
    match GitRepository::open_with(&program, &repo) {
        Err(Error::Refused { path, message }) => {
            assert_eq!(path, repo);
            assert!(message.contains("dubious ownership"), "{message}");
        }
        other => panic!("{other:?}"),
    }
    // A directory inside a working directory git refuses is not a repository: git is
    // never let climb to the one it would refuse.
    let work = scratch.path("work");
    let output = scratch
        .git()
        .args(["init", "-q"])
        .arg(&work)
        .output()
        .unwrap();
    assert!(output.status.success());
    let inside = work.join("sub");
    fs::create_dir(&inside).unwrap();
    match GitRepository::open_with(&program, &inside) {
        Err(Error::NotARepository { path, message }) => {
            assert_eq!(path, inside);
            assert!(message.contains("not a git repository"), "{message}");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_broken_history_fails_the_walk() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let repo = scratch.init_bare("r.git", RefFormat::Files);
    let tree = b"".to_vec();
    let tree_id = oid(Kind::Tree, &tree).unwrap();
    let absent = Oid::from_hex(b"2222222222222222222222222222222222222222").unwrap();
    let orphan = format!(
        "tree {tree_id}\nparent {absent}\nauthor A <a@x> 1 +0000\ncommitter A <a@x> 1 +0000\n\norphan\n"
    )
    .into_bytes();
    let orphan_id = oid(Kind::Commit, &orphan).unwrap();
    let objects = vec![(Kind::Tree, tree), (Kind::Commit, orphan)];
    scratch.write_objects(&repo, &objects);
    let git = GitRepository::open(&repo).unwrap();
    let result: Result<Vec<_>, _> = git.commits(&[orphan_id], &[]).unwrap().collect();
    match result {
        Err(Error::Failed {
            command, message, ..
        }) => {
            assert_eq!(command, "rev-list");
            assert!(message.contains(&absent.to_string()), "{message}");
        }
        other => panic!("{other:?}"),
    }
    let mut memory = urd_import::memory::MemoryRepository::new();
    for (kind, bytes) in objects {
        memory.insert(kind, bytes).unwrap();
    }
    let result: Result<Vec<_>, _> = memory.commits(&[orphan_id], &[]).unwrap().collect();
    assert!(
        matches!(result, Err(Error::Missing(id)) if id == absent),
        "{result:?}"
    );
}

#[test]
fn a_tag_of_a_missing_object_fails_the_references() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let repo = scratch.init_bare("r.git", RefFormat::Files);
    let absent = Oid::from_hex(b"3333333333333333333333333333333333333333").unwrap();
    let tag =
        format!("object {absent}\ntype commit\ntag t\ntagger A <a@x> 1 +0000\n\nt\n").into_bytes();
    let tag_id = oid(Kind::Tag, &tag).unwrap();
    scratch.write_objects(&repo, &[(Kind::Tag, tag.clone())]);
    scratch.ok_in(
        &repo,
        &["update-ref", "refs/tags/t", &tag_id.to_string()],
        b"",
    );
    let git = GitRepository::open(&repo).unwrap();
    match git.references() {
        Err(Error::Failed { command, .. }) => assert_eq!(command, "for-each-ref"),
        other => panic!("{other:?}"),
    }
    let mut memory = urd_import::memory::MemoryRepository::new();
    memory.insert(Kind::Tag, tag).unwrap();
    memory.set_reference(b"refs/tags/t".to_vec(), tag_id);
    assert!(matches!(memory.references(), Err(Error::Missing(id)) if id == absent));
    // A walk from it names what is missing, whichever reader walks.
    for result in [
        git.commits(&[tag_id], &[]).map(Iterator::count),
        memory.commits(&[tag_id], &[]).map(Iterator::count),
    ] {
        assert!(
            matches!(result, Err(Error::Missing(id)) if id == absent),
            "{result:?}"
        );
    }
}

/// The reader asks git for what git 2.39 and later know (`symbolic-ref --no-recurse`,
/// `cat-file --batch-command`): an older git is refused at once, naming both versions,
/// rather than failing later with its usage.
#[cfg(unix)]
#[test]
fn a_git_older_than_the_reader_needs_is_refused() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let repo = scratch.init_bare("r.git", RefFormat::Files);
    for (at, (said, refused)) in [
        ("git version 2.38.5", true),
        ("git version 1.9.0", true),
        ("git version 2.39.0", false),
        ("git version 2.43.0.vfs.0.0", false),
        ("git version 2.50.1 (Apple Git-155)", false),
        ("git version 3.0.0", false),
    ]
    .into_iter()
    .enumerate()
    {
        let program = support::script(
            &scratch,
            &format!("versioned-git-{at}"),
            &format!(
                "#!/bin/sh\nif [ \"$*\" = version ]; then echo '{said}'; exit 0; fi\nexec git \"$@\"\n"
            ),
        );
        match GitRepository::open_with(&program, &repo) {
            Err(Error::GitTooOld { found, needed, .. }) if refused => {
                assert_eq!(found, said.trim_start_matches("git version "));
                assert_eq!(needed, "2.39");
            }
            Ok(_) if !refused => {}
            other => panic!("{said}: {other:?}"),
        }
    }
}

/// Git is told never to look above the path given, by a list of directories in which the
/// separator of the list (`:`) can't be written. A directory whose name holds it, inside
/// a working directory, is still not taken for that working directory.
#[cfg(unix)]
#[test]
fn a_repository_above_is_never_taken_even_where_the_path_holds_the_separator() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let work = scratch.path("work");
    let output = scratch
        .git()
        .args(["init", "-q"])
        .arg(&work)
        .output()
        .unwrap();
    assert!(output.status.success());
    let inside = work.join("a:b").join("c");
    fs::create_dir_all(&inside).unwrap();
    // Git itself, told only that list, climbs to the working directory.
    let output = scratch
        .git()
        .arg("-C")
        .arg(&inside)
        .args(["rev-parse", "--show-prefix"])
        .env("GIT_CEILING_DIRECTORIES", inside.parent().unwrap())
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&output.stdout), "a:b/c/\n");
    match GitRepository::open(&inside) {
        Err(Error::NotARepository { path, .. }) => assert_eq!(path, inside),
        other => panic!("{other:?}"),
    }
    // Inside a repository of its own, the same.
    let bare = scratch.init_bare("x:y.git", RefFormat::Files);
    let objects = bare.join("objects");
    match GitRepository::open(&objects) {
        Err(Error::NotARepository { path, .. }) => assert_eq!(path, objects),
        other => panic!("{other:?}"),
    }
    // Where the path itself holds it, a repository opens.
    let repo = scratch.init_bare("p:q.git", RefFormat::Files);
    assert!(GitRepository::open(&repo).is_ok());
    let work = scratch.path("w:z");
    let output = scratch
        .git()
        .args(["init", "-q"])
        .arg(&work)
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(GitRepository::open(&work).is_ok());
    assert!(GitRepository::open(work.join(".git")).is_ok());
}
