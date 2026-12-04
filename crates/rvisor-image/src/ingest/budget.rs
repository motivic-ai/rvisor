use std::cell::{Cell, RefCell};
use std::io::{self, Read};

use flate2::read::GzDecoder;
use rvisor_blob::{BlobClass, BlobError, BlobId, BlobMeta, BlobStore};

use crate::error::ImageError;

use super::IngestOptions;

// ---------------------------------------------------------------------------
// Streaming Budgets
// ---------------------------------------------------------------------------

/// The byte budgets of one ingest as its readers spend them: the decompressed bytes all the
/// layers of the image have read so far, and the first budget a [`LimitedReader`] refused. The
/// `tar` crate hands that reader's `io::Error` back as an [`ImageError::Io`], which
/// [`Self::map_err`] turns back into the budget it broke.
pub(crate) struct IngestBudget {
    max_total_bytes: u64,
    total_bytes: Cell<u64>,
    tripped: RefCell<Option<String>>,
}

impl IngestBudget {
    pub(crate) fn new(opts: &IngestOptions) -> Self {
        Self {
            max_total_bytes: opts.max_total_uncompressed_bytes,
            total_bytes: Cell::new(0),
            tripped: RefCell::new(None),
        }
    }

    pub(super) fn total_message(&self) -> String {
        format!(
            "the image's layers are larger than the max_total_uncompressed_bytes budget of {} bytes",
            self.max_total_bytes
        )
    }

    /// Charge `bytes` the image took in without streaming them through a [`LimitedReader`] (a
    /// layer a registry pull had extracted before, a file handed over in memory).
    pub(crate) fn charge(&self, bytes: u64) -> Result<(), ImageError> {
        let total = self.total_bytes.get().saturating_add(bytes);
        if total > self.max_total_bytes {
            return Err(ImageError::InvalidArchive(self.total_message()));
        }
        self.total_bytes.set(total);
        Ok(())
    }

    fn trip(&self, message: String) -> io::Error {
        self.tripped
            .borrow_mut()
            .get_or_insert_with(|| message.clone());
        io::Error::new(io::ErrorKind::InvalidData, message)
    }

    /// The error to return for `err`: the budget a reader refused, if one did and `err` is the
    /// I/O error that refusal surfaced as.
    pub(crate) fn map_err(&self, err: ImageError) -> ImageError {
        match (err, self.tripped.borrow().as_ref()) {
            (ImageError::Io(_), Some(message)) => ImageError::InvalidArchive(message.clone()),
            (err, _) => err,
        }
    }

    pub(super) fn map_io(&self, err: io::Error) -> ImageError {
        self.map_err(ImageError::Io(err))
    }

    pub(super) fn total_bytes(&self) -> u64 {
        self.total_bytes.get()
    }
}

/// A `Read` adapter that fails as soon as its stream goes past `limit` bytes, and (when it
/// `counts_total`) past what is left of the image's [`IngestBudget`] total, so nothing behind it
/// buffers or decompresses more than the budget allows. A stream ending exactly at a budget fits.
pub(super) struct LimitedReader<'a, R> {
    inner: R,
    read: u64,
    limit: u64,
    /// What the stream is and the budget `limit` comes from, for the error.
    what: &'static str,
    budget_name: &'static str,
    counts_total: bool,
    budget: &'a IngestBudget,
}

impl<'a, R: Read> LimitedReader<'a, R> {
    /// The bytes of one archive file as stored, bounded by [`IngestOptions::max_archive_bytes`].
    pub(super) fn archive(
        inner: R,
        what: &'static str,
        opts: &IngestOptions,
        budget: &'a IngestBudget,
    ) -> Self {
        Self {
            inner,
            read: 0,
            limit: opts.max_archive_bytes,
            what,
            budget_name: "max_archive_bytes",
            counts_total: false,
            budget,
        }
    }

    /// The decompressed tar stream of one layer, bounded by
    /// [`IngestOptions::max_layer_uncompressed_bytes`] and the image's total.
    pub(super) fn layer(inner: R, limit: u64, budget: &'a IngestBudget) -> Self {
        Self::layer_at(inner, 0, limit, "a decompressed layer", budget)
    }

    /// Like [`Self::layer`], starting with `read` bytes already consumed in the same layer.
    pub(super) fn layer_at(
        inner: R,
        read: u64,
        limit: u64,
        what: &'static str,
        budget: &'a IngestBudget,
    ) -> Self {
        Self {
            inner,
            read,
            limit,
            what,
            budget_name: "max_layer_uncompressed_bytes",
            counts_total: true,
            budget,
        }
    }

    /// How many bytes `read` has consumed.
    pub(super) fn bytes_read(&self) -> u64 {
        self.read
    }
}

impl<R: Read> Read for LimitedReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut allowed = self.limit.saturating_sub(self.read);
        let total_left = self
            .budget
            .max_total_bytes
            .saturating_sub(self.budget.total_bytes.get());
        if self.counts_total {
            allowed = allowed.min(total_left);
        }
        if allowed == 0 {
            // At a budget: one more byte is a stream over it, none is one that fits exactly.
            let mut probe = [0u8; 1];
            if self.inner.read(&mut probe)? == 0 {
                return Ok(0);
            }
            let message = if self.read >= self.limit {
                format!(
                    "{} is larger than the {} budget of {} bytes",
                    self.what, self.budget_name, self.limit
                )
            } else {
                self.budget.total_message()
            };
            return Err(self.budget.trip(message));
        }
        let want = buf
            .len()
            .min(usize::try_from(allowed).unwrap_or(usize::MAX));
        let n = self.inner.read(&mut buf[..want])?;
        self.read += n as u64;
        if self.counts_total {
            self.budget
                .total_bytes
                .set(self.budget.total_bytes.get() + n as u64);
        }
        Ok(n)
    }
}

/// Count one more tar entry against `max`, refusing the one that goes over it.
pub(crate) fn count_entry(count: &mut u64, max: u64, what: &str) -> Result<(), ImageError> {
    *count += 1;
    if *count > max {
        return Err(ImageError::InvalidArchive(format!(
            "{what} has more entries than the max_layer_entries budget of {max}"
        )));
    }
    Ok(())
}

/// Sized adapter forwarding [`BlobStore`] calls to an arbitrary `S: BlobStore + ?Sized`
/// (allowing `split_fixed` and `ExtentPacker` to work over `&dyn BlobStore`).
pub(crate) struct StoreRef<'a, S: BlobStore + ?Sized>(pub &'a S);

impl<S: BlobStore + ?Sized> BlobStore for StoreRef<'_, S> {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        self.0.put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        self.0.get(id)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        self.0.get_range(id, offset, len)
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        self.0.head(id)
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        self.0.delete(id, expected_version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.0.list(class)
    }
}

// ---------------------------------------------------------------------------
// Auto-detecting Gzip / Plain Tar Reader
// ---------------------------------------------------------------------------

pub(super) enum MaybeGzipReader<R: Read> {
    Empty,
    OneByte(io::Chain<io::Cursor<[u8; 1]>, R>),
    Plain(io::Chain<io::Cursor<[u8; 2]>, R>),
    Gzip(Box<GzDecoder<io::Chain<io::Cursor<[u8; 2]>, R>>>),
}

impl<R: Read> MaybeGzipReader<R> {
    pub(super) fn new(mut inner: R) -> Result<Self, ImageError> {
        let mut magic = [0u8; 2];
        let mut n = 0usize;
        while n < 2 {
            match inner.read(&mut magic[n..]) {
                Ok(0) => break,
                Ok(k) => n += k,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(ImageError::Io(e)),
            }
        }
        match n {
            0 => Ok(Self::Empty),
            1 => Ok(Self::OneByte(io::Cursor::new([magic[0]]).chain(inner))),
            _ => {
                let chained = io::Cursor::new(magic).chain(inner);
                if magic == [0x1f, 0x8b] {
                    Ok(Self::Gzip(Box::new(GzDecoder::new(chained))))
                } else {
                    Ok(Self::Plain(chained))
                }
            }
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        matches!(self, Self::Empty)
    }
}

impl<R: Read> Read for MaybeGzipReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Empty => Ok(0),
            Self::OneByte(r) => r.read(buf),
            Self::Plain(r) => r.read(buf),
            Self::Gzip(r) => r.read(buf),
        }
    }
}
