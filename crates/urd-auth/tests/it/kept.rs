//! The file of tokens a user keeps, read from the disk: missing, it keeps none; its bound
//! holds to the byte, also for a file that grows while it is read; the disk's errors are
//! passed on, but an interrupted read is tried again.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use std::collections::BTreeMap;
use std::error::Error as _;
use std::ffi::OsString;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use urd_auth::kept::{self, KeptError, MAX_TOKENS_LEN};
use urd_env::sim::{Sim, SimEnv, SimFile, SimFs, SimLock};
use urd_env::{DirEntry, Env, File, Fs, LockKind, Metadata, OpenOptions};

/// What the file system of a test does, past what the simulated one does.
#[derive(Clone, Copy, Debug)]
enum Odd {
    /// Nothing more.
    Plain,
    /// The first read of each file opened is interrupted.
    Interrupted,
    /// The first read of each file opened fails.
    Failing,
    /// Each file opened says it holds a byte, whatever it holds: it grew since.
    Growing,
}

/// The simulated file system, with what `odd` says.
#[derive(Clone)]
struct OddFs {
    fs: SimFs,
    odd: Odd,
}

/// A simulated file, with what `odd` says.
struct OddFile {
    file: SimFile,
    odd: Odd,
    /// Whether its first read went by.
    read: AtomicBool,
}

impl File for OddFile {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        let first = !self.read.swap(true, Ordering::SeqCst);
        match self.odd {
            Odd::Interrupted if first => Err(io::ErrorKind::Interrupted.into()),
            Odd::Failing if first => Err(io::Error::other("the disk failed")),
            _ => self.file.read_at(buf, offset),
        }
    }

    fn write_all_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        self.file.write_all_at(buf, offset)
    }

    fn len(&self) -> io::Result<u64> {
        match self.odd {
            Odd::Growing => Ok(1),
            _ => self.file.len(),
        }
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        self.file.set_len(len)
    }

    fn sync_data(&self) -> io::Result<()> {
        self.file.sync_data()
    }

    fn metadata(&self) -> io::Result<Metadata> {
        self.file.metadata()
    }
}

impl Fs for OddFs {
    type File = OddFile;
    type Lock = SimLock;

    fn open(&self, path: &Path, options: &OpenOptions) -> io::Result<OddFile> {
        Ok(OddFile {
            file: self.fs.open(path, options)?,
            odd: self.odd,
            read: AtomicBool::new(false),
        })
    }

    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.fs.create_dir_all(path)
    }

    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
        self.fs.read_dir(path)
    }

    fn read_dir_with_metadata(&self, path: &Path) -> io::Result<Vec<(OsString, Metadata)>> {
        self.fs.read_dir_with_metadata(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.fs.rename(from, to)
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.fs.remove_file(path)
    }

    fn remove_dir(&self, path: &Path) -> io::Result<()> {
        self.fs.remove_dir(path)
    }

    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        self.fs.sync_dir(path)
    }

    fn sync_fs(&self, path: &Path) -> io::Result<()> {
        self.fs.sync_fs(path)
    }

    fn metadata(&self, path: &Path) -> io::Result<Metadata> {
        self.fs.metadata(path)
    }

    fn read_link(&self, path: &Path) -> io::Result<PathBuf> {
        self.fs.read_link(path)
    }

    fn symlink(&self, target: &Path, link: &Path) -> io::Result<()> {
        self.fs.symlink(target, link)
    }

    fn set_executable(&self, path: &Path, executable: bool) -> io::Result<()> {
        self.fs.set_executable(path, executable)
    }

    fn try_lock(&self, path: &Path, kind: LockKind) -> io::Result<Option<SimLock>> {
        self.fs.try_lock(path, kind)
    }
}

/// What `script` gives, run on a simulated machine.
fn on_a_machine<T, F, Fut>(script: F) -> T
where
    T: Send + 'static,
    F: FnOnce(SimEnv) -> Fut + 'static,
    Fut: Future<Output = T> + 'static,
{
    let out = Arc::new(Mutex::new(None));
    let kept = Arc::clone(&out);
    let mut sim = Sim::new(1);
    sim.client("user", move |env: SimEnv| async move {
        let found = script(env).await;
        *kept.lock().unwrap() = Some(found);
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
    out.lock().unwrap().take().unwrap()
}

/// The file of tokens of the tests.
fn tokens_file() -> PathBuf {
    PathBuf::from("/home/ada/.config/urd").join(kept::TOKENS_FILE)
}

/// Writes `bytes` as the file of tokens.
fn write(env: &SimEnv, bytes: &[u8]) {
    let fs = env.fs();
    fs.create_dir_all(tokens_file().parent().unwrap()).unwrap();
    let file = fs
        .open(
            &tokens_file(),
            &OpenOptions {
                truncate: true,
                ..OpenOptions::create()
            },
        )
        .unwrap();
    file.write_all_at(bytes, 0).unwrap();
}

/// A file of tokens that keeps one, padded with a comment to `len` bytes.
fn padded(len: u64) -> Vec<u8> {
    let mut text = b"[tokens]\n\"https://forge.example\" = \"abc\"\n#".to_vec();
    let len = usize::try_from(len).unwrap();
    assert!(text.len() < len);
    text.resize(len, b'x');
    text
}

/// What reading the file of tokens through a file system that does what `odd` says gives.
fn read(env: &SimEnv, odd: Odd) -> Result<BTreeMap<String, String>, KeptError> {
    let fs = OddFs {
        fs: env.fs().clone(),
        odd,
    };
    kept::read(&fs, &tokens_file())
}

/// Why `found` says the file is not one of tokens.
fn why(found: Result<BTreeMap<String, String>, KeptError>) -> String {
    match found {
        Err(KeptError::Invalid { why, .. }) => why,
        other => panic!("{other:?}"),
    }
}

/// The one token [`padded`] keeps.
fn one_token() -> BTreeMap<String, String> {
    BTreeMap::from([("https://forge.example".to_owned(), "abc".to_owned())])
}

#[test]
fn a_missing_file_keeps_no_token_and_one_holds_up_to_its_bound_to_the_byte() {
    assert_eq!(MAX_TOKENS_LEN, 1 << 20);
    let found = on_a_machine(|env| async move {
        let missing = read(&env, Odd::Plain).unwrap();
        write(&env, &padded(64));
        let small = read(&env, Odd::Plain).unwrap();
        write(&env, &padded(MAX_TOKENS_LEN));
        let at_the_bound = read(&env, Odd::Plain).unwrap();
        write(&env, &padded(MAX_TOKENS_LEN + 1));
        let past_it = why(read(&env, Odd::Plain));
        (missing, small, at_the_bound, past_it)
    });
    let (missing, small, at_the_bound, past_it) = found;
    assert!(missing.is_empty());
    assert_eq!(small, one_token());
    assert_eq!(at_the_bound, one_token());
    assert_eq!(past_it, "it is too large");
}

#[test]
fn a_file_that_grew_past_the_bound_since_its_length_was_taken_is_too_large() {
    let found = on_a_machine(|env| async move {
        write(&env, &padded(MAX_TOKENS_LEN));
        let at_the_bound = read(&env, Odd::Growing).unwrap();
        write(&env, &padded(MAX_TOKENS_LEN + 1));
        let past_it = why(read(&env, Odd::Growing));
        (at_the_bound, past_it)
    });
    assert_eq!(found, (one_token(), "it is too large".to_owned()));
}

#[test]
fn the_errors_of_the_disk_are_passed_on_but_an_interrupted_read_is_tried_again() {
    let found = on_a_machine(|env| async move {
        write(&env, &padded(64));
        let interrupted = read(&env, Odd::Interrupted).unwrap();
        let failed = read(&env, Odd::Failing);
        // A folder where the file should be is no file of tokens, and no missing one.
        let folder = env.fs().clone();
        folder.remove_file(&tokens_file()).unwrap();
        folder.create_dir_all(&tokens_file()).unwrap();
        let unopened = read(&env, Odd::Plain);
        (interrupted, failed, unopened)
    });
    let (interrupted, failed, unopened) = found;
    assert_eq!(interrupted, one_token());
    for error in [failed, unopened] {
        let error = error.unwrap_err();
        let KeptError::Io(cause) = &error else {
            panic!("{error:?}");
        };
        assert_ne!(cause.kind(), io::ErrorKind::NotFound);
        let source = error.source().expect("an error of the disk has its cause");
        assert_eq!(source.to_string(), cause.to_string());
    }
}
