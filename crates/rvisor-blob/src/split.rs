//! Blob splitting rules for whole immutable objects and packed dirty extents.
//!
//! Two distinct split rules keep every stored blob at or below `cap` (typically
//! [`DEFAULT_BLOB_CAP`](crate::DEFAULT_BLOB_CAP)):
//!
//! 1. **Fixed-offset splitting ([`split_fixed`]):** Whole immutable objects (images, warden
//!    builds) are cut at exact multiples of `cap` in their own offset space so identical
//!    content at identical offsets produces identical [`BlobId`]s across independent writers.
//! 2. **Dirty-extent packing ([`ExtentPacker`]):** Dirty byte runs from a snapshot are packed
//!    sequentially into data blobs up to `cap`, with runs larger than `cap` split cleanly
//!    across consecutive blobs.

use rvisor_protocol::BlobId;

use crate::error::BlobError;
use crate::store::BlobStore;

/// Contiguous byte slice inside a stored data blob.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct BlobSlice {
    pub blob_id: BlobId,
    pub offset: u32,
    pub len: u32,
}

fn validate_cap(cap: usize) -> Result<(), BlobError> {
    if cap == 0 || cap > u32::MAX as usize {
        return Err(BlobError::InvalidBlobCap(cap));
    }
    Ok(())
}

/// Split a whole immutable byte object at exact multiples of `cap`, storing each chunk as a
/// [`BlobClass::Data`](rvisor_protocol::BlobClass::Data) blob in `store`.
///
/// Returns the ordered list of [`BlobSlice`]s covering `data` (empty when `data` is empty).
pub fn split_fixed<S: BlobStore + ?Sized>(
    store: &S,
    data: &[u8],
    cap: usize,
) -> Result<Vec<BlobSlice>, BlobError> {
    validate_cap(cap)?;
    if data.is_empty() {
        return Ok(Vec::new());
    }

    let mut slices = Vec::with_capacity(data.len().div_ceil(cap));
    for chunk in data.chunks(cap) {
        let (blob_id, _meta) = store.put_data(chunk)?;
        slices.push(BlobSlice {
            blob_id,
            offset: 0,
            len: chunk.len() as u32,
        });
    }
    Ok(slices)
}

#[derive(Copy, Clone, Debug)]
struct PendingEntry {
    run_index: usize,
    offset: u32,
    len: u32,
}

/// Packs dirty byte runs into [`BlobClass::Data`](rvisor_protocol::BlobClass::Data) blobs of at
/// most `cap` bytes, returning the [`BlobSlice`] mapping for every pushed run in order.
///
/// Sub-cap runs that do not fit in the remaining space of the current batch trigger a flush
/// first so each sub-cap run remains a single contiguous [`BlobSlice`]. Runs exceeding `cap`
/// are split cleanly into `cap`-sized blobs plus any trailing remainder packed into the next
/// batch.
pub struct ExtentPacker<'a, S: BlobStore + ?Sized> {
    store: &'a S,
    cap: usize,
    buf: Vec<u8>,
    pending: Vec<PendingEntry>,
    runs: Vec<Vec<BlobSlice>>,
    blobs_written: usize,
}

impl<'a, S: BlobStore + ?Sized> ExtentPacker<'a, S> {
    /// Create a new [`ExtentPacker`] targeting `store` with maximum blob size `cap`.
    pub fn new(store: &'a S, cap: usize) -> Result<Self, BlobError> {
        validate_cap(cap)?;
        Ok(Self {
            store,
            cap,
            buf: Vec::new(),
            pending: Vec::new(),
            runs: Vec::new(),
            blobs_written: 0,
        })
    }

    /// Return the configured maximum blob size in bytes.
    pub fn cap(&self) -> usize {
        self.cap
    }

    /// Return the number of buffered bytes awaiting flush.
    pub fn pending_len(&self) -> usize {
        self.buf.len()
    }

    /// Return the number of data blobs written so far.
    pub fn blobs_written(&self) -> usize {
        self.blobs_written
    }

    /// Append a dirty byte run to the packer, flushing full batches as needed.
    ///
    /// Returns the zero-based run index corresponding to the entry in the vector returned by
    /// [`ExtentPacker::finish`].
    pub fn push(&mut self, data: &[u8]) -> Result<usize, BlobError> {
        let run_index = self.runs.len();
        self.runs.push(Vec::new());

        if data.is_empty() {
            return Ok(run_index);
        }

        if data.len() <= self.cap {
            if !self.buf.is_empty() && self.buf.len() + data.len() > self.cap {
                self.flush()?;
            }
            let offset = self.buf.len() as u32;
            self.buf.extend_from_slice(data);
            self.pending.push(PendingEntry {
                run_index,
                offset,
                len: data.len() as u32,
            });
            if self.buf.len() == self.cap {
                self.flush()?;
            }
            return Ok(run_index);
        }

        // Run exceeds `cap`: flush any prior batch, emit full `cap`-sized blobs directly,
        // and keep any non-empty remainder buffered for subsequent runs.
        if !self.buf.is_empty() {
            self.flush()?;
        }

        for chunk in data.chunks(self.cap) {
            if chunk.len() == self.cap {
                let (blob_id, _meta) = self.store.put_data(chunk)?;
                self.blobs_written += 1;
                self.runs[run_index].push(BlobSlice {
                    blob_id,
                    offset: 0,
                    len: chunk.len() as u32,
                });
            } else {
                let offset = self.buf.len() as u32;
                self.buf.extend_from_slice(chunk);
                self.pending.push(PendingEntry {
                    run_index,
                    offset,
                    len: chunk.len() as u32,
                });
            }
        }

        Ok(run_index)
    }

    /// Flush the currently buffered batch (if non-empty) into a data blob in `store`.
    pub fn flush(&mut self) -> Result<(), BlobError> {
        if self.buf.is_empty() {
            return Ok(());
        }

        let (blob_id, _meta) = self.store.put_data(&self.buf)?;
        self.blobs_written += 1;

        for entry in self.pending.drain(..) {
            self.runs[entry.run_index].push(BlobSlice {
                blob_id,
                offset: entry.offset,
                len: entry.len,
            });
        }
        self.buf.clear();
        Ok(())
    }

    /// Flush any remaining buffered bytes and return the [`BlobSlice`] mapping for every run
    /// pushed into this packer, in push order.
    pub fn finish(mut self) -> Result<Vec<Vec<BlobSlice>>, BlobError> {
        self.flush()?;
        Ok(self.runs)
    }
}
