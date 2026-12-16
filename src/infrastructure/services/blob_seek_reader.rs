//! A blob as `std::io::Read + Seek`, fetched in ranges on demand.
//!
//! For the synchronous parsers that want a seekable source and only ever
//! look at a small part of it: the creation time of a video sits in one
//! `moov` atom (at the start or at the END of the file), an office
//! document's date in one zip entry behind the central directory, a PDF's
//! in its trailer. Before this reader those parsers were handed a copy of
//! the whole blob in the temp directory (`stream_blob_to_tempfile`): a
//! 12 GiB video was written out once more, into what is a RAM disk on
//! many systems, to read a few kilobytes of it.
//!
//! What it costs instead, whatever the blob's size:
//!
//! * **memory:** at most [`CACHED_BLOCKS`] blocks of [`BLOCK_BYTES`]
//!   (4 MiB), evicted oldest first;
//! * **temp space:** none;
//! * **I/O:** only the blocks a parser actually reads. A seek costs
//!   nothing by itself. [`BlobSeekReader::fetched_bytes`] reports the
//!   total, so tests can pin that a parser did not read the file through.
//!
//! Reads go through [`BlobHandler::read_blob_range_stream`], so chunk
//! manifests, encryption, the cache tier and the tenant's blob namespace
//! all apply as for any other read.
//!
//! **Blocking.** `read` waits for the fetch with `Handle::block_on`, so a
//! reader may only be USED on a blocking thread (`spawn_blocking`), never
//! on a runtime worker. It is opened in async code, where it captures the
//! runtime handle and the caller's tenant (a task-local, which a blocking
//! thread does not inherit).

use std::collections::VecDeque;
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::{Bytes, BytesMut};
use futures::StreamExt;
use tokio::runtime::Handle;

use crate::common::errors::DomainError;
use crate::common::tenant_context;
use crate::domain::entities::tenant::TenantId;
use crate::infrastructure::services::blob_handler::BlobHandler;

/// Bytes fetched per request to the blob store.
pub const BLOCK_BYTES: u64 = 1024 * 1024;
/// Blocks kept in memory.
pub const CACHED_BLOCKS: usize = 4;

pub struct BlobSeekReader {
    blobs: Arc<BlobHandler>,
    hash: String,
    len: u64,
    pos: u64,
    handle: Handle,
    tenant: Option<TenantId>,
    /// `(block index, bytes)`, most recently fetched last.
    blocks: VecDeque<(u64, Bytes)>,
    fetched: Arc<AtomicU64>,
}

impl BlobSeekReader {
    /// Open `hash` for reading. Call from async code, for the tenant whose
    /// blob it is; use the reader inside `spawn_blocking`.
    pub async fn open(blobs: Arc<BlobHandler>, hash: &str) -> Result<Self, DomainError> {
        let len = blobs.blob_size(hash).await?;
        Ok(Self {
            blobs,
            hash: hash.to_string(),
            len,
            pos: 0,
            handle: Handle::current(),
            tenant: tenant_context::current(),
            blocks: VecDeque::with_capacity(CACHED_BLOCKS),
            fetched: Arc::new(AtomicU64::new(0)),
        })
    }

    /// Size of the blob in bytes.
    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Bytes fetched from the blob store so far. The handle outlives the
    /// reader, for a caller that gives the reader away to a parser.
    pub fn fetched_bytes(&self) -> Arc<AtomicU64> {
        self.fetched.clone()
    }

    fn block(&mut self, index: u64) -> io::Result<Bytes> {
        if let Some((_, bytes)) = self.blocks.iter().find(|(i, _)| *i == index) {
            return Ok(bytes.clone());
        }
        let start = index * BLOCK_BYTES;
        let end = (start + BLOCK_BYTES).min(self.len);
        let blobs = self.blobs.clone();
        let hash = self.hash.clone();
        let fetch = async move {
            let mut stream = blobs
                .read_blob_range_stream(&hash, start, Some(end))
                .await
                .map_err(|e| io::Error::other(e.to_string()))?;
            let mut out = BytesMut::with_capacity((end - start) as usize);
            while let Some(part) = stream.next().await {
                out.extend_from_slice(&part?);
            }
            Ok::<Bytes, io::Error>(out.freeze())
        };
        let bytes = match self.tenant {
            Some(tenant) => self.handle.block_on(tenant_context::scope(tenant, fetch)),
            None => self.handle.block_on(fetch),
        }?;
        if bytes.len() as u64 != end - start {
            // A short block would be read as the end of the file by a
            // parser: a wrong answer, not a missing one.
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("blob range {start}..{end} returned {} bytes", bytes.len()),
            ));
        }
        self.fetched
            .fetch_add(bytes.len() as u64, Ordering::Relaxed);
        if self.blocks.len() == CACHED_BLOCKS {
            self.blocks.pop_front();
        }
        self.blocks.push_back((index, bytes.clone()));
        Ok(bytes)
    }
}

impl Read for BlobSeekReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.pos >= self.len {
            return Ok(0);
        }
        let index = self.pos / BLOCK_BYTES;
        let block = self.block(index)?;
        let within = (self.pos - index * BLOCK_BYTES) as usize;
        let n = buf.len().min(block.len() - within);
        buf[..n].copy_from_slice(&block[within..within + n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for BlobSeekReader {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let target = match to {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::End(d) => self.len.checked_add_signed(d),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
        };
        match target {
            Some(n) => {
                // Past the end is allowed, as for a file: reads return 0.
                self.pos = n;
                Ok(n)
            }
            None => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "seek before the start of the blob",
            )),
        }
    }
}
