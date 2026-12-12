//! The contents: each chunk of the stream's commands, its contents stored, then given on in
//! order, so that a commit is made only once every content before it in the stream is
//! stored. Several chunks are stored at once, each in calls within the bounds of one.

use std::collections::VecDeque;
use std::sync::Arc;

use tokio::sync::mpsc::{Receiver, Sender};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use urd_engine::{MAX_CALL_BYTES, MAX_ITEMS, RepoApi};

use super::parse::{Contents, Parsed};
use super::shared::{Gauge, Shared};
use super::{Stop, StreamError, repository};

/// The chunks stored at once.
const JOBS: usize = 4;

/// The contents stage: stores the contents of each chunk of `input`, and gives the chunk on
/// to `out`, in order.
pub(super) async fn contents<A: RepoApi + Clone + 'static>(
    api: A,
    mut input: Receiver<Vec<Parsed>>,
    out: Sender<Vec<Parsed>>,
    shared: Arc<Shared>,
) -> Result<(), Stop> {
    let mut jobs: VecDeque<JoinHandle<Result<Vec<Parsed>, Stop>>> = VecDeque::new();
    let mut ended = false;
    while !ended {
        let chunk = input.recv().await.ok_or(Stop::Aborted)?;
        ended = matches!(chunk.last(), Some(Parsed::End));
        jobs.push_back(tokio::spawn(store(api.clone(), chunk, Arc::clone(&shared))));
        while jobs.len() > JOBS || (ended && !jobs.is_empty()) {
            let Some(job) = jobs.pop_front() else {
                break;
            };
            let chunk = match job.await {
                Ok(chunk) => chunk?,
                Err(error) => {
                    return Err(Stop::Failed(StreamError::Stopped(error.to_string())));
                }
            };
            out.send(chunk).await.map_err(|_| Stop::Aborted)?;
        }
    }
    Ok(())
}

/// Stores the contents of `chunk`, in calls of at most [`MAX_ITEMS`] contents and
/// [`MAX_CALL_BYTES`] bytes, and gives the chunk back with each stored.
async fn store<A: RepoApi>(
    api: A,
    mut chunk: Vec<Parsed>,
    shared: Arc<Shared>,
) -> Result<Vec<Parsed>, Stop> {
    let start = Instant::now();
    let mut call: Vec<Vec<u8>> = Vec::new();
    let mut call_bytes = 0;
    let mut at: Vec<usize> = Vec::new();
    let (mut count, mut total) = (0, 0);
    let indices: Vec<usize> = (0..chunk.len())
        .filter(|&i| matches!(chunk[i].contents(), Some(Contents::Bytes(_))))
        .collect();
    for (n, &index) in indices.iter().enumerate() {
        let Some(Contents::Bytes(bytes)) = chunk[index].contents() else {
            continue;
        };
        let bytes = std::mem::take(bytes);
        call_bytes += bytes.len() as u64;
        call.push(bytes);
        at.push(index);
        let next = indices.get(n + 1).map(|&next| chunk[next].len_of());
        let full =
            next.is_none_or(|next| call.len() == MAX_ITEMS || call_bytes + next > MAX_CALL_BYTES);
        if full {
            let sizes: Vec<u64> = call.iter().map(|bytes| bytes.len() as u64).collect();
            let ids = api
                .put_contents(std::mem::take(&mut call))
                .await
                .map_err(repository("storing contents"))?;
            for ((&index, id), size) in at.iter().zip(ids).zip(&sizes) {
                if let Some(contents) = chunk[index].contents() {
                    *contents = Contents::Stored { id, size: *size };
                }
            }
            count += sizes.len() as u64;
            total += call_bytes;
            shared.release(Gauge::ContentBytes, call_bytes);
            at.clear();
            call_bytes = 0;
        }
    }
    shared.stages(|stages| stages.upload.add(start.elapsed(), count, total));
    Ok(chunk)
}

impl Parsed {
    /// The bytes of the contents it carries, not stored yet; 0 for none.
    fn len_of(&self) -> u64 {
        match self {
            Self::Blob {
                contents: Contents::Bytes(bytes),
                ..
            }
            | Self::Change {
                contents: Some(Contents::Bytes(bytes)),
                ..
            } => bytes.len() as u64,
            _ => 0,
        }
    }
}
