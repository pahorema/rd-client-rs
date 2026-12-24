//! Writing what one connection receives to the partial file.

use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::task::JoinHandle;

use super::error::TransferError;
use super::partial::Partial;

/// Data waits in memory at most about this long, so a slow connection with a large buffer
/// shows up in the checkpoints too.
const MAX_BUFFERED_TIME: Duration = Duration::from_secs(1);
/// Buffers are not split below this size.
const MIN_SPLIT_BUFFER: usize = 64 * 1024;

/// Fills one buffer from the network while the previous one is written on the blocking pool.
#[derive(Debug)]
pub(super) struct ChunkWriter {
    partial: Arc<Partial>,
    chunk: usize,
    /// Where in the chunk the buffered bytes go.
    position: u64,
    buffer: Vec<u8>,
    /// A buffer this full is written.
    capacity: usize,
    last_write: Instant,
    /// The write under way; it gives its buffer back.
    writing: Option<JoinHandle<io::Result<Vec<u8>>>>,
}

impl ChunkWriter {
    /// Continues chunk `chunk` at `position`, using about `buffer_size` bytes of memory, less
    /// when only `remaining` bytes are to come.
    pub(super) fn new(
        partial: Arc<Partial>,
        chunk: usize,
        position: u64,
        buffer_size: usize,
        remaining: Option<u64>,
    ) -> Self {
        let half = (buffer_size / 2).max(buffer_size.min(MIN_SPLIT_BUFFER));
        let capacity = remaining
            .and_then(|remaining| usize::try_from(remaining).ok())
            .map_or(half, |remaining| half.min(remaining));
        Self {
            partial,
            chunk,
            position,
            buffer: Vec::with_capacity(capacity),
            capacity,
            last_write: Instant::now(),
            writing: None,
        }
    }

    /// Takes the next `bytes` of the chunk; waits when the disk falls behind.
    pub(super) async fn write(&mut self, bytes: &[u8]) -> Result<(), TransferError> {
        if !self.buffer.is_empty() && self.buffer.len() + bytes.len() > self.capacity {
            self.submit().await?;
        }
        self.buffer.extend_from_slice(bytes);
        if self.buffer.len() >= self.capacity || self.last_write.elapsed() >= MAX_BUFFERED_TIME {
            self.submit().await?;
        }
        Ok(())
    }

    /// Writes everything taken so far. Must be called before the chunk continues elsewhere.
    pub(super) async fn finish(mut self) -> Result<(), TransferError> {
        if !self.buffer.is_empty() {
            self.submit().await?;
        }
        self.written().await.map(drop)
    }

    /// Hands the buffer to the blocking pool once the previous one was written.
    async fn submit(&mut self) -> Result<(), TransferError> {
        let mut empty = self.written().await?;
        empty.clear();
        let full = std::mem::replace(&mut self.buffer, empty);
        let (partial, chunk, position) = (Arc::clone(&self.partial), self.chunk, self.position);
        self.position += full.len() as u64;
        self.last_write = Instant::now();
        self.writing = Some(tokio::task::spawn_blocking(move || {
            partial.write_chunk(chunk, position, &full)?;
            Ok(full)
        }));
        Ok(())
    }

    /// Waits for the write under way and returns its buffer.
    async fn written(&mut self) -> Result<Vec<u8>, TransferError> {
        let Some(writing) = self.writing.take() else {
            return Ok(Vec::new());
        };
        let failure = match writing.await {
            Ok(Ok(buffer)) => return Ok(buffer),
            Ok(Err(error)) => self.partial.error(error),
            Err(error) => TransferError::Interrupted(error.to_string()),
        };
        // What follows a failed write must not be written: it would hide the gap.
        self.buffer.clear();
        Err(failure)
    }
}
