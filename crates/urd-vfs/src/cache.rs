//! The content cache: the contents of files of the base, each in a read-only file named by
//! its id, shared by every workspace of a machine.

use std::io;
use std::path::{Path, PathBuf};

use urd_env::{Env, File as _, FileOf, Fs, OpenOptions};
use urd_types::id::ContentId;

/// A folder of contents, each in a file named by the hex of its id under a folder of its
/// first two digits: `ab/cdef…`.
///
/// A content is written to a file of its own under `tmp/`, made durable, and renamed into
/// place: a file at its name is always whole, after a crash too. Two writers of one content
/// both rename the same bytes there. Nothing is ever changed in place, so a backend may pass
/// these files through to the kernel, and the overlay clone them.
#[derive(Clone, Debug)]
pub struct FileCache<E: Env> {
    env: E,
    dir: PathBuf,
}

/// The folder of the files being written, in the cache's folder.
const TMP_DIR: &str = "tmp";

impl<E: Env> FileCache<E> {
    /// The cache in the folder `dir`, made if missing.
    ///
    /// # Errors
    ///
    /// If the disk fails.
    pub async fn open(env: E, dir: &Path) -> io::Result<Self> {
        let (fs, tmp) = (env.fs().clone(), dir.join(TMP_DIR));
        env.blocking(move || fs.create_dir_all(&tmp)).await?;
        Ok(Self {
            env,
            dir: dir.to_path_buf(),
        })
    }

    /// The path of the content `id`.
    pub fn path(&self, id: ContentId) -> PathBuf {
        let hex = id.to_string();
        self.dir.join(&hex[..2]).join(&hex[2..])
    }

    /// Opens the content `id` to read, or `None` if the cache lacks it.
    ///
    /// # Errors
    ///
    /// If the disk fails.
    pub fn open_content(&self, id: ContentId) -> io::Result<Option<FileOf<E>>> {
        match self
            .env
            .fs()
            .open(&self.path(id), &OpenOptions::read_only())
        {
            Ok(file) => Ok(Some(file)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Keeps `bytes` as the content `id`, which they must be.
    ///
    /// # Errors
    ///
    /// [`io::ErrorKind::InvalidData`] if `bytes` are not the content `id`, or the disk
    /// fails.
    pub async fn put(&self, id: ContentId, bytes: Vec<u8>) -> io::Result<()> {
        if ContentId::of(&bytes) != id {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("the bytes given for the content {id} are not it"),
            ));
        }
        let mut random = [0; 8];
        self.env.fill_random(&mut random)?;
        let tmp = self
            .dir
            .join(TMP_DIR)
            .join(format!("{id}.{}", u64::from_le_bytes(random)));
        let path = self.path(id);
        let fs = self.env.fs().clone();
        self.env
            .blocking(move || {
                if let Some(dir) = path.parent() {
                    fs.create_dir_all(dir)?;
                }
                let file = fs.open(&tmp, &OpenOptions::create_new())?;
                let written = file
                    .write_all_at(&bytes, 0)
                    .and_then(|()| file.sync_data())
                    .and_then(|()| fs.rename(&tmp, &path));
                if written.is_err() {
                    let _ = fs.remove_file(&tmp);
                }
                written
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;

    use urd_env::sim::{SimBuilder, SimEnv};

    use super::*;

    /// Runs `software` as the one client of a simulation, to its end.
    fn in_sim<Fut: Future<Output = io::Result<()>> + 'static>(
        software: impl FnOnce(SimEnv) -> Fut,
    ) {
        let mut sim = SimBuilder::new(1).build();
        sim.client("cache", software).unwrap();
        sim.run().unwrap();
    }

    #[test]
    fn a_content_put_opens_with_its_bytes_and_one_missing_opens_as_none() {
        in_sim(|env| async move {
            let cache = FileCache::open(env.clone(), Path::new("/cache")).await?;
            let id = ContentId::of(b"bytes");
            assert!(cache.open_content(id)?.is_none());
            let wrong = cache.put(id, b"other".to_vec()).await.unwrap_err();
            assert_eq!(wrong.kind(), io::ErrorKind::InvalidData);
            assert!(cache.open_content(id)?.is_none());
            cache.put(id, b"bytes".to_vec()).await?;
            let file = cache.open_content(id)?.expect("the content put");
            let mut bytes = vec![0; 5];
            file.read_exact_at(&mut bytes, 0)?;
            assert_eq!(bytes, b"bytes");
            assert_eq!(file.len()?, 5);

            // Something else than a file at a content's name is a failure, not a lack.
            let odd = ContentId::of(b"odd");
            env.fs().create_dir_all(&cache.path(odd))?;
            assert!(cache.open_content(odd).is_err());
            Ok(())
        });
    }
}
