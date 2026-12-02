//! Capture paused RAM in the same linear byte order used by the monitor's RAM stream.
//! Full writes borrow aligned input directly and retain at most one partial 4 KiB page.
//! Offset reads use one window (64 KiB or one saving host page, whichever is larger).
//! The extent writer buffers at most one `blob_cap` of RAM data. The returned tree also
//! needs metadata proportional to its populated runs and nodes, and a delta keeps one
//! pending override per dirty run until `finish`.
//!
//! # Not implemented yet
//!
//! - Host-page-sized zero runs. The extent writers omit each zero 4 KiB page, so a mixed
//!   16 KiB host page can restore as several pieces. Unaligned resident data is filled by
//!   copy. Zero pieces rely on the restore destination starting zeroed. A missing piece
//!   smaller than a host page cannot be handed to a restore that takes whole host pages.
//! - Capture of memory attached to mapped devices.

use std::io::{self, Write};
use std::ops::Range;

use rvisor_blob::{
    BlobStore, EXTENT_PAGE_SIZE, ExtentDeltaWriter, ExtentTree, ExtentTreeWriter, ExtentWriteStats,
};

use crate::PagerError;

const PAGE: usize = EXTENT_PAGE_SIZE as usize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RamCaptureStats {
    pub bytes_supplied: u64,
    /// Supplied bytes in all-zero extent pages, including zero overrides.
    pub zero_bytes: u64,
    pub extent: ExtentWriteStats,
}

#[derive(Debug)]
pub struct CapturedRam {
    pub tree: ExtentTree,
    pub host_page_size: u64,
    pub stats: RamCaptureStats,
}

fn validate_page_size(size: u64) -> Result<(), PagerError> {
    if !size.is_power_of_two() || size < EXTENT_PAGE_SIZE {
        return Err(PagerError::InvalidRequest(format!(
            "invalid saving host page size {size}"
        )));
    }
    Ok(())
}

fn captured(
    tree: ExtentTree,
    extent: ExtentWriteStats,
    page_size: u64,
    zero_pages: u64,
) -> CapturedRam {
    CapturedRam {
        tree,
        host_page_size: page_size,
        stats: RamCaptureStats {
            bytes_supplied: extent.dirty_bytes_submitted,
            zero_bytes: zero_pages * EXTENT_PAGE_SIZE,
            extent,
        },
    }
}

/// A complete RAM stream. Only `finish` publishes the tree.
pub struct FullRamCapture<'a, S: BlobStore + ?Sized> {
    writer: ExtentTreeWriter<'a, S>,
    ram_bytes: u64,
    page_size: u64,
    written: u64,
    partial: [u8; PAGE],
}

impl<'a, S: BlobStore + ?Sized> FullRamCapture<'a, S> {
    pub fn new(
        store: &'a S,
        ram_bytes: u64,
        host_page_size: u64,
        blob_cap: usize,
    ) -> Result<Self, PagerError> {
        validate_page_size(host_page_size)?;
        Ok(Self {
            writer: ExtentTree::writer(store, ram_bytes, blob_cap)?,
            ram_bytes,
            page_size: host_page_size,
            written: 0,
            partial: [0; PAGE],
        })
    }

    pub fn finish(self) -> Result<CapturedRam, PagerError> {
        if self.written != self.ram_bytes {
            return Err(PagerError::InvalidRequest(format!(
                "short RAM stream: supplied {} of {} bytes",
                self.written, self.ram_bytes
            )));
        }
        let zero_pages = self.writer.zero_pages_skipped();
        let (tree, stats) = self.writer.finish()?;
        Ok(captured(tree, stats, self.page_size, zero_pages))
    }
}

impl<S: BlobStore + ?Sized> Write for FullRamCapture<'_, S> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() as u64 > self.ram_bytes - self.written {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "RAM stream exceeds ram_bytes",
            ));
        }
        let aligned = buf.len() / PAGE * PAGE;
        let buffered = (self.written % EXTENT_PAGE_SIZE) as usize;
        let used = if buffered == 0 && aligned != 0 {
            self.writer
                .write_range(self.written, &buf[..aligned])
                .map_err(io::Error::other)?;
            aligned
        } else {
            let take = buf.len().min(PAGE - buffered);
            self.partial[buffered..buffered + take].copy_from_slice(&buf[..take]);
            if buffered + take == PAGE {
                self.writer
                    .write_range(self.written - buffered as u64, &self.partial)
                    .map_err(io::Error::other)?;
            }
            take
        };
        self.written += used as u64;
        Ok(used)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Dirty ranges in ascending order. Gaps keep the previous tree's contents.
pub struct DeltaRamCapture<'a, S: BlobStore + ?Sized> {
    writer: ExtentDeltaWriter<'a, S>,
    ram_bytes: u64,
    page_size: u64,
}

impl<'a, S: BlobStore + ?Sized> DeltaRamCapture<'a, S> {
    pub fn new(
        store: &'a S,
        base: &'a ExtentTree,
        host_page_size: u64,
        blob_cap: usize,
    ) -> Result<Self, PagerError> {
        validate_page_size(host_page_size)?;
        Ok(Self {
            writer: base.delta_writer(store, blob_cap)?,
            ram_bytes: base.total_size(),
            page_size: host_page_size,
        })
    }

    pub fn write_range(&mut self, offset: u64, bytes: &[u8]) -> Result<(), PagerError> {
        let len = bytes.len() as u64;
        let end = offset.checked_add(len).ok_or(PagerError::OutOfBounds {
            offset,
            len,
            total: self.ram_bytes,
        })?;
        validate_range(&(offset..end), self.ram_bytes, self.page_size)?;
        Ok(self.writer.write_range(offset, bytes)?)
    }

    pub fn finish(self) -> Result<CapturedRam, PagerError> {
        let zero_pages = self.writer.zero_pages_skipped();
        let (tree, stats) = self.writer.finish()?;
        Ok(captured(tree, stats, self.page_size, zero_pages))
    }
}

fn validate_range(range: &Range<u64>, ram_bytes: u64, page_size: u64) -> Result<(), PagerError> {
    if range.start > range.end
        || range.end > ram_bytes
        || !range.start.is_multiple_of(page_size)
        || (range.end != ram_bytes && !range.end.is_multiple_of(page_size))
    {
        return Err(PagerError::InvalidRequest(format!(
            "invalid RAM range {range:?} for {ram_bytes} bytes and page size {page_size}"
        )));
    }
    Ok(())
}

/// Read all RAM, or only the given dirty ranges relative to a base tree. A file supplies
/// `|buf, offset| file.read_exact_at(buf, offset)`. An empty dirty list reads nothing.
pub fn capture_ram<S: BlobStore + ?Sized>(
    store: &S,
    ram_bytes: u64,
    host_page_size: u64,
    blob_cap: usize,
    dirty: Option<(&ExtentTree, &[Range<u64>])>,
    read_exact_at: impl FnMut(&mut [u8], u64) -> io::Result<()>,
) -> Result<CapturedRam, PagerError> {
    if let Some((base, ranges)) = dirty {
        if base.total_size() != ram_bytes {
            return Err(PagerError::InvalidRequest(
                "RAM length differs from base tree".into(),
            ));
        }
        let mut capture = DeltaRamCapture::new(store, base, host_page_size, blob_cap)?;
        read_ranges(
            ram_bytes,
            host_page_size,
            ranges,
            read_exact_at,
            |offset, bytes| capture.write_range(offset, bytes),
        )?;
        capture.finish()
    } else {
        let mut capture = FullRamCapture::new(store, ram_bytes, host_page_size, blob_cap)?;
        read_ranges(
            ram_bytes,
            host_page_size,
            std::slice::from_ref(&(0..ram_bytes)),
            read_exact_at,
            |_, bytes| Ok(capture.write_all(bytes)?),
        )?;
        capture.finish()
    }
}

fn read_ranges(
    ram_bytes: u64,
    page_size: u64,
    ranges: &[Range<u64>],
    mut read_exact_at: impl FnMut(&mut [u8], u64) -> io::Result<()>,
    mut write: impl FnMut(u64, &[u8]) -> Result<(), PagerError>,
) -> Result<(), PagerError> {
    let window = page_size.max(64 * 1024);
    let mut buf = Vec::new();
    let mut end = 0;
    for range in ranges {
        validate_range(range, ram_bytes, page_size)?;
        if range.start < end {
            return Err(PagerError::InvalidRequest(
                "dirty RAM ranges overlap or are out of order".into(),
            ));
        }
        end = range.end;
        let mut pos = range.start;
        while pos < end {
            let len = usize::try_from(window.min(end - pos))
                .map_err(|_| PagerError::InvalidRequest("RAM read window exceeds usize".into()))?;
            if buf.len() < len {
                buf.try_reserve_exact(len - buf.len())
                    .map_err(io::Error::other)?;
                buf.resize(len, 0);
            }
            read_exact_at(&mut buf[..len], pos)?;
            write(pos, &buf[..len])?;
            pos += len as u64;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rvisor_blob::{BlobClass, EXTENT_LEAF_SPAN, MemoryStore};

    #[test]
    fn wholly_zero_ram_stores_only_the_tree() {
        let store = MemoryStore::new();
        let ram = [0; 5 * PAGE];
        let mut sink = FullRamCapture::new(&store, ram.len() as u64, 4096, 4096).unwrap();
        for chunk in ram.chunks(79) {
            sink.write_all(chunk).unwrap();
        }
        let capture = sink.finish().unwrap();
        assert!(store.list(Some(BlobClass::Data)).unwrap().is_empty());
        assert_eq!(capture.stats.zero_bytes, ram.len() as u64);
        assert_eq!(capture.stats.bytes_supplied, ram.len() as u64);
        assert_eq!(capture.tree.read_bytes(&store, 0, ram.len()).unwrap(), ram);
    }

    #[test]
    fn delta_rewrites_only_two_leaves_including_zero_override_and_last_page() {
        let store = MemoryStore::new();
        let mut ram = vec![1; 5 * EXTENT_LEAF_SPAN as usize];
        let size = ram.len();
        let full = |bytes: &[u8]| {
            let mut sink = FullRamCapture::new(&store, size as u64, 4096, 65536).unwrap();
            sink.write_all(bytes).unwrap();
            sink.finish().unwrap().tree
        };
        let base = full(&ram);
        let mut sink = DeltaRamCapture::new(&store, &base, 4096, 65536).unwrap();
        ram[..PAGE].fill(0);
        ram[size - PAGE..].fill(13);
        sink.write_range(0, &ram[..PAGE]).unwrap();
        sink.write_range((size - PAGE) as u64, &ram[size - PAGE..])
            .unwrap();
        let delta = sink.finish().unwrap();
        assert_eq!(delta.stats.bytes_supplied, 8192);
        assert_eq!(delta.stats.zero_bytes, 4096);
        assert_eq!(delta.stats.extent.data_bytes_written, 4096);
        assert_eq!(delta.stats.extent.index_nodes_written, 3);
        assert_eq!(delta.stats.extent.subtrees_reused, 3);
        assert_eq!(
            delta.tree.read_bytes(&store, 0, size).unwrap(),
            full(&ram).read_bytes(&store, 0, size).unwrap()
        );
        assert_eq!(base.read_bytes(&store, 0, PAGE).unwrap(), vec![1; PAGE]);
    }

    #[test]
    fn rejects_short_or_oversized_stream_and_invalid_dirty_ranges() {
        let store = MemoryStore::new();
        let host = 16384;
        let size = 3 * host + 4096;
        let mut short = FullRamCapture::new(&store, size, host, 0).unwrap();
        short.write_all(&[7; 73]).unwrap();
        assert!(short.finish().is_err());
        let mut full = FullRamCapture::new(&store, size, host, 0).unwrap();
        assert!(full.write_all(&vec![0; size as usize + 1]).is_err());
        full.write_all(&vec![0; size as usize]).unwrap();
        let base = full.finish().unwrap().tree;
        let delta = || DeltaRamCapture::new(&store, &base, host, 0).unwrap();
        for (offset, len) in [
            (0, 4096),
            (4096, 16384),
            (0, 16385),
            (size, 4096),
            (u64::MAX, 4096),
        ] {
            assert!(delta().write_range(offset, &vec![1; len]).is_err());
        }
        for next in [0, host] {
            let mut sink = delta();
            sink.write_range(host, &vec![1; 32768]).unwrap();
            assert!(sink.write_range(next, &vec![2; 16384]).is_err());
        }
        let mut sink = delta();
        sink.write_range(3 * host, &[8; 4096]).unwrap();
        assert_eq!(
            sink.finish()
                .unwrap()
                .tree
                .read_bytes(&store, 3 * host, 4096)
                .unwrap(),
            vec![8; 4096]
        );
        for page in [0, 3, 2048] {
            assert!(FullRamCapture::new(&store, size, page, 0).is_err());
            assert!(DeltaRamCapture::new(&store, &base, page, 0).is_err());
        }
    }

    #[test]
    fn empty_dirty_list_reuses_base_without_reading_and_read_errors_abort_capture() {
        let store = MemoryStore::new();
        let (tree, _) = ExtentTree::write_full(&store, &[2; PAGE], 0, &[]).unwrap();
        let same = capture_ram(&store, 4096, 4096, 0, Some((&tree, &[])), |_, _| {
            panic!("unexpected read")
        })
        .unwrap();
        assert_eq!(same.tree, tree);
        assert_eq!(same.stats.bytes_supplied, 0);
        assert_eq!(same.stats.extent.index_nodes_written, 0);
        assert!(
            capture_ram(&store, 8192, 4096, 0, Some((&tree, &[])), |_, _| panic!(
                "unexpected read"
            ))
            .is_err()
        );
        let failed = capture_ram(&store, 4096, 4096, 0, None, |_, _| {
            Err(io::ErrorKind::UnexpectedEof.into())
        });
        assert!(
            matches!(failed, Err(PagerError::Io(err)) if err.kind() == io::ErrorKind::UnexpectedEof)
        );
    }
}
