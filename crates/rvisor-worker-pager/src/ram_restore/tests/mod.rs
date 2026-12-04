use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::BorrowedFd;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use rvisor_blob::{BlobId, BlobStore, EXTENT_PAGE_SIZE, ExtentSource, ExtentTree, MemoryStore};

use crate::client::ResolvedRange;
use crate::error::PagerError;

use super::{BlobRangeSource, RamRegion};

mod plan;
mod resolver;

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-ram-restore-unit-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum RegionOp {
    MapPiece {
        image_offset: u64,
        file_offset: u64,
        len: u64,
    },
    Fill {
        image_offset: u64,
        len: u64,
    },
}

struct MemoryRamRegion {
    page_size: u64,
    inner: Mutex<(Vec<u8>, Vec<RegionOp>)>,
    fail_next: Mutex<Option<usize>>,
}

impl MemoryRamRegion {
    fn new(ram_bytes: usize, page_size: u64) -> Self {
        Self {
            page_size,
            inner: Mutex::new((vec![0u8; ram_bytes], Vec::new())),
            fail_next: Mutex::new(None),
        }
    }

    /// Inject a single `io::Error` after `skip` successful `map_piece`/`fill` calls.
    fn fail_after(&self, skip: usize) {
        *self.fail_next.lock().unwrap() = Some(skip);
    }

    fn check_injected_error(&self) -> io::Result<()> {
        let mut guard = self.fail_next.lock().unwrap();
        if let Some(remaining) = *guard {
            if remaining == 0 {
                *guard = None;
                return Err(io::Error::other("injected region failure"));
            }
            *guard = Some(remaining - 1);
        }
        Ok(())
    }

    fn image(&self) -> Vec<u8> {
        self.inner.lock().unwrap().0.clone()
    }

    fn ops(&self) -> Vec<RegionOp> {
        self.inner.lock().unwrap().1.clone()
    }

    fn write_guest_bytes(&self, offset: usize, bytes: &[u8]) {
        let mut guard = self.inner.lock().unwrap();
        guard.0[offset..offset + bytes.len()].copy_from_slice(bytes);
    }
}

impl RamRegion for MemoryRamRegion {
    fn map_piece(
        &self,
        image_offset: u64,
        file: BorrowedFd<'_>,
        file_offset: u64,
        len: u64,
    ) -> io::Result<()> {
        self.check_injected_error()?;
        assert!(
            image_offset.is_multiple_of(self.page_size)
                && file_offset.is_multiple_of(self.page_size)
                && len.is_multiple_of(self.page_size),
            "map_piece called with unaligned args: img={image_offset} file={file_offset} len={len} page={}",
            self.page_size
        );
        let dup = File::from(file.try_clone_to_owned()?);
        let mut buf = vec![0u8; len as usize];
        dup.read_exact_at(&mut buf, file_offset)?;

        let mut guard = self.inner.lock().unwrap();
        let start = image_offset as usize;
        let end = start + buf.len();
        if end > guard.0.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "map_piece out of region bounds",
            ));
        }
        guard.0[start..end].copy_from_slice(&buf);
        guard.1.push(RegionOp::MapPiece {
            image_offset,
            file_offset,
            len,
        });
        Ok(())
    }

    fn fill(&self, image_offset: u64, bytes: &[u8]) -> io::Result<()> {
        self.check_injected_error()?;
        let mut guard = self.inner.lock().unwrap();
        let start = image_offset as usize;
        let end = start + bytes.len();
        if end > guard.0.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "fill out of region bounds",
            ));
        }
        guard.0[start..end].copy_from_slice(bytes);
        guard.1.push(RegionOp::Fill {
            image_offset,
            len: bytes.len() as u64,
        });
        Ok(())
    }

    fn host_page_size(&self) -> u64 {
        self.page_size
    }
}

struct MemoryBlobEntry {
    path: PathBuf,
    total_len: u64,
    present_units: HashSet<u32>,
}

struct InMemorySource {
    dir: TempDir,
    store: Arc<MemoryStore>,
    unit_bytes: u64,
    blobs: HashMap<BlobId, MemoryBlobEntry>,
    query_calls: Arc<AtomicU64>,
    resolve_calls: Arc<AtomicU64>,
    fetches_per_unit: Arc<Mutex<HashMap<(BlobId, u32), u64>>>,
    resolve_delay: Duration,
    coalesce_resolve_span: bool,
}

impl InMemorySource {
    fn new(label: &str, store: Arc<MemoryStore>, unit_bytes: u64) -> Self {
        Self {
            dir: TempDir::new(label),
            store,
            unit_bytes,
            blobs: HashMap::new(),
            query_calls: Arc::new(AtomicU64::new(0)),
            resolve_calls: Arc::new(AtomicU64::new(0)),
            fetches_per_unit: Arc::new(Mutex::new(HashMap::new())),
            resolve_delay: Duration::ZERO,
            coalesce_resolve_span: false,
        }
    }

    fn with_resolve_delay(mut self, delay: Duration) -> Self {
        self.resolve_delay = delay;
        self
    }

    fn with_coalesced_resolve_span(mut self) -> Self {
        self.coalesce_resolve_span = true;
        self
    }

    fn ensure_entry(&mut self, blob_id: BlobId) -> &mut MemoryBlobEntry {
        if !self.blobs.contains_key(&blob_id) {
            let data = self.store.get(&blob_id).expect("blob in store");
            let path = self.dir.0.join(format!("blob-{}", self.blobs.len()));
            let f = OpenOptions::new()
                .create(true)
                .truncate(true)
                .read(true)
                .write(true)
                .open(&path)
                .expect("create sparse file");
            f.set_len(data.len() as u64).expect("set_len");
            self.blobs.insert(
                blob_id,
                MemoryBlobEntry {
                    path,
                    total_len: data.len() as u64,
                    present_units: HashSet::new(),
                },
            );
        }
        self.blobs.get_mut(&blob_id).unwrap()
    }

    fn warm_unit(&mut self, blob_id: BlobId, unit_idx: u32) {
        let data = self.store.get(&blob_id).expect("blob in store");
        let unit_bytes = self.unit_bytes;
        let entry = self.ensure_entry(blob_id);
        let start = u64::from(unit_idx) * unit_bytes;
        let end = (start + unit_bytes).min(entry.total_len);
        if start < end {
            let f = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&entry.path)
                .expect("open cache file");
            f.write_all_at(&data[start as usize..end as usize], start)
                .expect("write unit");
            entry.present_units.insert(unit_idx);
        }
    }

    fn warm_all(&mut self, tree: &ExtentTree) {
        for run in tree.all_runs() {
            if let ExtentSource::Blob {
                blob_id,
                blob_offset,
            } = run.source
            {
                let start_u = (u64::from(blob_offset) / self.unit_bytes) as u32;
                let end_u = ((u64::from(blob_offset) + run.len - 1) / self.unit_bytes) as u32;
                for u in start_u..=end_u {
                    self.warm_unit(blob_id, u);
                }
            }
        }
    }

    fn total_unit_fetches(&self) -> u64 {
        self.fetches_per_unit.lock().unwrap().values().sum()
    }
}

impl BlobRangeSource for InMemorySource {
    fn query_present(
        &mut self,
        blob_id: BlobId,
        offset: u64,
        len: u64,
    ) -> Result<Option<ResolvedRange>, PagerError> {
        self.query_calls.fetch_add(1, Ordering::Relaxed);
        let Some(entry) = self.blobs.get(&blob_id) else {
            return Ok(None);
        };
        let end = offset.checked_add(len).ok_or(PagerError::OutOfBounds {
            offset,
            len,
            total: entry.total_len,
        })?;
        if end > entry.total_len {
            return Err(PagerError::OutOfBounds {
                offset,
                len,
                total: entry.total_len,
            });
        }
        if len == 0 {
            return Ok(None);
        }
        let first = (offset / self.unit_bytes) as u32;
        let last = ((end - 1) / self.unit_bytes) as u32;
        let Some(start_u) = (first..=last).find(|u| entry.present_units.contains(u)) else {
            return Ok(None);
        };
        let mut end_u = start_u;
        while end_u < last && entry.present_units.contains(&(end_u + 1)) {
            end_u += 1;
        }
        let present_offset = u64::from(start_u) * self.unit_bytes;
        let present_end = ((u64::from(end_u) + 1) * self.unit_bytes).min(entry.total_len);
        let file = File::open(&entry.path)?;
        Ok(Some(ResolvedRange {
            file,
            present_offset,
            present_len: present_end - present_offset,
            total_len: entry.total_len,
        }))
    }

    fn resolve_range(
        &mut self,
        blob_id: BlobId,
        offset: u64,
        len: u64,
    ) -> Result<ResolvedRange, PagerError> {
        self.resolve_calls.fetch_add(1, Ordering::Relaxed);
        if !self.resolve_delay.is_zero() {
            thread::sleep(self.resolve_delay);
        }
        let data = self.store.get(&blob_id)?;
        let total_len = data.len() as u64;
        let end = offset.checked_add(len).ok_or(PagerError::OutOfBounds {
            offset,
            len,
            total: total_len,
        })?;
        if end > total_len {
            return Err(PagerError::OutOfBounds {
                offset,
                len,
                total: total_len,
            });
        }
        let first = (offset / self.unit_bytes) as u32;
        let last = if len == 0 {
            first
        } else {
            ((end - 1) / self.unit_bytes) as u32
        };
        let _ = self.ensure_entry(blob_id);
        for u in first..=last {
            let already = self.blobs[&blob_id].present_units.contains(&u);
            if !already {
                self.warm_unit(blob_id, u);
                *self
                    .fetches_per_unit
                    .lock()
                    .unwrap()
                    .entry((blob_id, u))
                    .or_insert(0) += 1;
            }
        }
        let mut span_first = first;
        let mut span_last = last;
        if self.coalesce_resolve_span {
            let present = &self.blobs[&blob_id].present_units;
            while span_first > 0 && present.contains(&(span_first - 1)) {
                span_first -= 1;
            }
            while present.contains(&(span_last + 1)) {
                span_last += 1;
            }
        }
        let present_offset = u64::from(span_first) * self.unit_bytes;
        let present_end = ((u64::from(span_last) + 1) * self.unit_bytes).min(total_len);
        let file = File::open(&self.blobs[&blob_id].path)?;
        Ok(ResolvedRange {
            file,
            present_offset,
            present_len: present_end - present_offset,
            total_len,
        })
    }
}

fn pattern_bytes(len: usize, seed: u8) -> Vec<u8> {
    let mut out = vec![0u8; len];
    let mut s = 0x9E37_79B9_7F4A_7C15u64 ^ (u64::from(seed) << 40);
    for (i, b) in out.iter_mut().enumerate() {
        s = s
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407 ^ (i as u64));
        let v = (s >> 56) as u8;
        *b = if v == 0 { 0xA5 } else { v };
    }
    out
}

/// Build a sample RAM image with leading zero run, a small data run, a middle zero run,
/// a multi-unit data run (3 fetch units = 768 KiB), and a trailing zero run.
fn build_sample_ram_image(unit: usize) -> Vec<u8> {
    let mut ram = vec![0u8; 6 * unit];
    // [0, 1*unit): zero
    // [1*unit, 1*unit + 32 KiB): small data run
    let small = pattern_bytes(32 * 1024, 1);
    ram[unit..unit + 32 * 1024].copy_from_slice(&small);
    // [1*unit + 32 KiB, 2*unit): zero
    // [2*unit, 5*unit): 3-unit data run (768 KiB when unit = 256 KiB)
    let multi = pattern_bytes(3 * unit, 2);
    ram[2 * unit..5 * unit].copy_from_slice(&multi);
    // [5*unit, 6*unit): zero
    ram
}

struct ScriptedSource(std::vec::IntoIter<(PathBuf, bool)>);

impl BlobRangeSource for ScriptedSource {
    fn query_present(
        &mut self,
        _: BlobId,
        _: u64,
        _: u64,
    ) -> Result<Option<ResolvedRange>, PagerError> {
        let (path, lock) = self.0.next().expect("scripted answer");
        let file = File::open(path)?;
        if lock {
            file.try_lock_shared().expect("shared lock");
        }
        Ok(Some(ResolvedRange {
            file,
            present_offset: 0,
            present_len: EXTENT_PAGE_SIZE,
            total_len: EXTENT_PAGE_SIZE,
        }))
    }

    fn resolve_range(&mut self, _: BlobId, _: u64, _: u64) -> Result<ResolvedRange, PagerError> {
        unreachable!()
    }
}

#[derive(Default)]
struct RecordingSource {
    calls: Vec<(BlobId, u64, u64)>,
    fail_at: Option<usize>,
    reply: Option<(u64, u64, u64)>,
}

impl BlobRangeSource for RecordingSource {
    fn query_present(
        &mut self,
        _: BlobId,
        _: u64,
        _: u64,
    ) -> Result<Option<ResolvedRange>, PagerError> {
        unreachable!()
    }

    fn resolve_range(
        &mut self,
        blob_id: BlobId,
        offset: u64,
        len: u64,
    ) -> Result<ResolvedRange, PagerError> {
        self.calls.push((blob_id, offset, len));
        if self.fail_at == Some(self.calls.len()) {
            return Err(PagerError::InvalidRequest("scripted failure".into()));
        }
        let (present_offset, present_len, total_len) =
            self.reply.unwrap_or((offset, len, offset + len));
        Ok(ResolvedRange {
            file: File::open("/dev/null")?,
            present_offset,
            present_len,
            total_len,
        })
    }
}
