//! Fetching the chunks of a file into its partial file.

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use reqwest::Response;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use super::checkpoint::Identity;
use super::connection::{ByteRange, Context};
use super::error::TransferError;
use super::partial::Partial;
use super::plan::ChunkRange;
use super::probe::{RemoteFile, check_answer, fetch_sample};
use super::writer::ChunkWriter;

/// Retries of one chunk in a row after passing failures.
const MAX_CHUNK_RETRIES: u32 = 5;
/// A request that brought at least this much makes up for the failures before it: a long
/// transfer may be interrupted often, as long as it advances.
const RETRY_RESET_BYTES: u64 = 1024 * 1024;
/// Longest wait before retrying a chunk, unless the server asks for more.
const MAX_BACKOFF: Duration = Duration::from_secs(10);
/// The per-read timeout grows by at least this much after each retry.
const MIN_TIMEOUT_INCREMENT: Duration = Duration::from_secs(1);
/// Bytes fetched again to check that a partial file belongs to the remote one.
const SAMPLE_LEN: u64 = 64 * 1024;
/// A sample with fewer different byte values, such as padding, could come from any file.
const MIN_DISTINCT_BYTES: usize = 16;

/// Whether the data in `partial`, left by an earlier run, may continue with data of `remote`:
/// both describe the same version of the file, and the last bytes written of a chunk are what
/// the server sends for them now.
pub(crate) async fn can_continue(
    context: &Context,
    remote: &RemoteFile,
    partial: &Arc<Partial>,
) -> Result<bool, TransferError> {
    let same_version = partial
        .identity()
        .zip(Identity::of(remote).as_ref())
        .is_some_and(|(saved, current)| saved.matches(current));
    if !same_version {
        return Ok(false);
    }
    let Some((range, local)) = local_sample(partial).await? else {
        return Ok(false);
    };
    match fetch_sample(context, remote, range, local.len()).await {
        Ok(served) => Ok(served == local),
        Err(error) if error.is_transient() || matches!(error, TransferError::Cancelled) => {
            Err(error)
        }
        Err(error) => {
            tracing::debug!("Unable to compare the partial file with the server's: {error}");
            Ok(false)
        }
    }
}

/// The last bytes written of the most advanced chunk in which these tell files apart.
async fn local_sample(
    partial: &Arc<Partial>,
) -> Result<Option<(ByteRange, Vec<u8>)>, TransferError> {
    let mut chunks: Vec<_> = partial
        .chunks()
        .filter(|(_, written)| *written > 0)
        .collect();
    chunks.sort_by_key(|(_, written)| std::cmp::Reverse(*written));
    for (chunk, written) in chunks {
        let end = chunk.start + written;
        let start = end - written.min(SAMPLE_LEN);
        let len = usize::try_from(end - start).unwrap_or(usize::MAX);
        let sample = partial.read(start, len).await?;
        if sample.iter().collect::<HashSet<_>>().len() >= MIN_DISTINCT_BYTES {
            let end = Some(end - 1);
            return Ok(Some((ByteRange { start, end }, sample)));
        }
    }
    Ok(None)
}

/// Downloads what is missing of `remote` into `partial` and returns the final size in bytes.
///
/// When a multi-connection attempt fails with a passing error before any byte arrived, the
/// whole file is fetched once more over a single connection.
pub(crate) async fn fetch_file(
    context: &Arc<Context>,
    remote: &RemoteFile,
    partial: &mut Arc<Partial>,
) -> Result<u64, TransferError> {
    let multi_connection = partial.chunks().len() > 1;
    match fetch_chunks(context, remote, partial, Connections::Configured).await {
        Ok(()) => {}
        Err(error)
            if multi_connection
                && error.is_transient()
                && context.received() == 0
                && !context.cancel.is_cancelled() =>
        {
            tracing::warn!(
                "Multi-connection download failed ({error}), retrying over a single connection"
            );
            *partial = Arc::new(partial.start_over(remote, 1).await?);
            fetch_chunks(context, remote, partial, Connections::Single).await?;
        }
        Err(error) => return Err(error),
    }
    let size = remote.size.unwrap_or_else(|| partial.received());
    partial.finish(size).await?;
    Ok(size)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Connections {
    /// Up to the configured number of parallel connections, re-read live.
    Configured,
    Single,
}

/// Fetches the unfinished chunks of `partial` with bounded concurrency while saving checkpoints.
///
/// The first failure stops all of them, with one exception: a chunk that keeps failing while
/// others advance may be one connection more than the server serves. It goes back in line and
/// the download continues over the connections that work.
async fn fetch_chunks(
    context: &Arc<Context>,
    remote: &RemoteFile,
    partial: &Arc<Partial>,
    connections: Connections,
) -> Result<(), TransferError> {
    let attempt = context.cancel.child_token();
    let chunks = partial.chunks();
    let ranged = chunks.len() > 1;
    let timeout = context.config().read_timeout();
    let mut pending: VecDeque<Chunk> = chunks
        .enumerate()
        .map(|(index, (range, position))| Chunk {
            index,
            range,
            position,
            failures: 0,
            timeout,
            ranged,
            through_link: false,
        })
        .filter(|chunk| chunk.remaining() != Some(0))
        .collect();
    let mut running = JoinSet::new();
    let mut accepted = match connections {
        Connections::Configured => usize::MAX,
        Connections::Single => 1,
    };
    let mut config = context.config.clone();
    let mut config_open = true;
    let mut failure = None;
    let saving = partial.keep_saving();
    tokio::pin!(saving);
    loop {
        if failure.is_none() {
            let limit = config
                .borrow()
                .effective_parallel_connections()
                .min(accepted);
            while running.len() < limit
                && let Some(chunk) = pending.pop_front()
            {
                let worker = ChunkWorker {
                    context: Arc::clone(context),
                    remote: remote.clone(),
                    partial: Arc::clone(partial),
                    cancel: attempt.clone(),
                };
                running.spawn(worker.run(chunk));
            }
        }
        if running.is_empty() {
            break;
        }
        let error = tokio::select! {
            Some(joined) = running.join_next() => match joined {
                Ok(Ok(())) => continue,
                Ok(Err((chunk, error)))
                    if failure.is_none()
                        && error.is_retryable()
                        && !running.is_empty()
                        && context.received() > 0 =>
                {
                    accepted = running.len();
                    tracing::debug!("Continuing over {accepted} connection(s): {error}");
                    pending.push_front(Chunk { failures: 0, ..chunk });
                    continue;
                }
                Ok(Err((_, error))) => error,
                Err(error) => TransferError::Interrupted(error.to_string()),
            },
            error = &mut saving, if failure.is_none() => error,
            changed = config.changed(), if config_open => {
                config_open = changed.is_ok();
                continue;
            }
        };
        if failure.is_none() {
            failure = Some(error);
            attempt.cancel();
        }
    }
    failure.map_or(Ok(()), Err)
}

/// How one request of a chunk ended.
enum Fetched {
    /// The range is complete or the stream ended.
    Finished,
    /// The download was paused; the connection was dropped and is reopened on resume.
    Paused,
}

/// Progress of one chunk.
#[derive(Debug, Clone, Copy)]
struct Chunk {
    index: usize,
    range: ChunkRange,
    /// Bytes of the range written so far.
    position: u64,
    /// Failures in a row.
    failures: u32,
    /// Current per-read timeout.
    timeout: Duration,
    /// Whether the chunk is one of several, so even its first request names its range.
    ranged: bool,
    /// Whether requests go to the original link instead of the address it redirected to.
    through_link: bool,
}

impl Chunk {
    fn remaining(self) -> Option<u64> {
        self.range
            .len()
            .map(|len| len.saturating_sub(self.position))
    }
}

struct ChunkWorker {
    context: Arc<Context>,
    remote: RemoteFile,
    partial: Arc<Partial>,
    cancel: CancellationToken,
}

impl ChunkWorker {
    /// Fetches the chunk, retrying passing failures when it can continue where it stopped.
    /// A failure comes with the chunk as far as it got.
    async fn run(self, mut chunk: Chunk) -> Result<(), (Chunk, TransferError)> {
        let base_timeout = chunk.timeout;
        let increment = base_timeout.max(MIN_TIMEOUT_INCREMENT);
        let max_timeout = base_timeout + increment * MAX_CHUNK_RETRIES;
        loop {
            let started_at = chunk.position;
            let error = match self.fetch(&mut chunk).await {
                Ok(Fetched::Paused) => continue,
                Ok(Fetched::Finished) => match chunk.remaining() {
                    Some(remaining) if remaining > 0 => TransferError::Incomplete {
                        received: chunk.position,
                        expected: chunk.position + remaining,
                    },
                    _ => return Ok(()),
                },
                Err(error) => error,
            };
            if self.cancel.is_cancelled() {
                return Err((chunk, TransferError::Cancelled));
            }
            if error.is_refusal() && !chunk.through_link && self.remote.url != self.remote.link {
                // The address behind a redirect may have expired: follow the link again.
                chunk.through_link = true;
                continue;
            }
            if chunk.position - started_at >= RETRY_RESET_BYTES {
                chunk.failures = 0;
            }
            let resumable = self.remote.supports_ranges || chunk.position == 0;
            if !(error.is_retryable() && resumable && chunk.failures < MAX_CHUNK_RETRIES) {
                return Err((chunk, error));
            }
            chunk.failures += 1;
            let delay = backoff(base_timeout, chunk.failures).max(error.retry_after());
            tracing::debug!(
                "Chunk at {} failed ({error}), retry {} in {delay:?}",
                chunk.range.start,
                chunk.failures
            );
            if let Err(cancelled) = Context::sleep(&self.cancel, delay).await {
                return Err((chunk, cancelled));
            }
            chunk.timeout = (chunk.timeout + increment).min(max_timeout);
        }
    }

    /// Sends one request for the rest of the chunk and writes what arrives.
    async fn fetch(&self, chunk: &mut Chunk) -> Result<Fetched, TransferError> {
        self.context.wait_while_paused(&self.cancel).await?;
        if chunk.remaining() == Some(0) {
            return Ok(Fetched::Finished);
        }
        // A chunk names its range when it is one of several or continues a previous request
        // (open-ended when the size is unknown).
        let range = (chunk.ranged || chunk.position > 0).then_some(ByteRange {
            start: chunk.range.start + chunk.position,
            end: chunk.range.end,
        });
        let url = if chunk.through_link {
            &self.remote.link
        } else {
            &self.remote.url
        };
        let mut response = self
            .context
            .get(url, range, self.remote.validator(), &self.cancel)
            .await?;
        check_answer(&response, range, &self.remote)?;
        let mut writer = ChunkWriter::new(
            Arc::clone(&self.partial),
            chunk.index,
            chunk.position,
            self.context.config().effective_buffer_size(),
            chunk.remaining(),
        );
        let result = self.copy_body(&mut response, &mut writer, chunk).await;
        // Bytes counted in `chunk.position` must reach the file before anything else happens.
        writer.finish().await?;
        result
    }

    async fn copy_body(
        &self,
        response: &mut Response,
        writer: &mut ChunkWriter,
        chunk: &mut Chunk,
    ) -> Result<Fetched, TransferError> {
        loop {
            if self.context.is_paused() {
                if self.remote.supports_ranges {
                    return Ok(Fetched::Paused);
                }
                // Without ranges the connection is the only way to continue: keep it open.
                self.context.wait_while_paused(&self.cancel).await?;
            }
            let remaining = chunk.remaining();
            if remaining == Some(0) {
                return Ok(Fetched::Finished);
            }
            let Some(bytes) = Context::next_bytes(response, chunk.timeout, &self.cancel).await?
            else {
                return Ok(Fetched::Finished);
            };
            let bytes = bytes.as_ref();
            // A server may send more than it was asked for.
            let len = remaining
                .and_then(|remaining| usize::try_from(remaining).ok())
                .map_or(bytes.len(), |remaining| remaining.min(bytes.len()));
            writer.write(&bytes[..len]).await?;
            let taken = len as u64;
            chunk.position += taken;
            self.context.add_received(taken);
            let limit = self.context.config.borrow().max_speed;
            let wait = self.context.throttle.reserve(taken, limit);
            if !wait.is_zero() {
                Context::sleep(&self.cancel, wait).await?;
            }
        }
    }
}

/// A random delay in `[0, min(10 s, base · 2^(failures − 1))]`.
fn backoff(base: Duration, failures: u32) -> Duration {
    let exponent = failures.saturating_sub(1).min(16);
    let window = base.saturating_mul(1 << exponent).min(MAX_BACKOFF);
    let window_ms = u64::try_from(window.as_millis()).unwrap_or(u64::MAX);
    Duration::from_millis(fastrand::u64(0..=window_ms))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_window_doubles_and_is_capped() {
        let base = Duration::from_millis(100);
        for _ in 0..200 {
            assert!(backoff(base, 1) <= Duration::from_millis(100));
            assert!(backoff(base, 3) <= Duration::from_millis(400));
            assert!(backoff(Duration::from_secs(5), 5) <= MAX_BACKOFF);
        }
    }
}
