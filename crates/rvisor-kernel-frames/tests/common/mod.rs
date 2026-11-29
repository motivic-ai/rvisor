//! Shared page-aligned mock `Host` implementation for `rvisor-kernel-frames`
//! integration tests.
//!
//! Uses `std::alloc::alloc_zeroed` / `dealloc` directly with exposed raw-pointer
//! provenance (matching OS `mmap`/`munmap` semantics with no `Box` `noalias`
//! retagging on `HashMap` moves).

#![allow(dead_code)]

use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};

use rvisor_kernel_core::{Host, HostError, HostRegion, RegionId, init_host};

struct OwnedRegion {
    ptr: *mut u8,
    layout: Layout,
}

// SAFETY: `OwnedRegion` owns an exclusive page-aligned heap allocation returned by
// `alloc_zeroed` and is only freed in `Drop` once `Host::release_region` removes it.
unsafe impl Send for OwnedRegion {}
// SAFETY: Concurrent access to guest bytes inside the allocation is synchronized
// through atomic/raw-pointer operations in `rvisor-kernel-frames`.
unsafe impl Sync for OwnedRegion {}

impl OwnedRegion {
    fn alloc_zeroed_pages(len: usize) -> Result<(Self, usize, usize), HostError> {
        let pages = len.div_ceil(4096);
        let actual_len = pages.checked_mul(4096).ok_or(HostError::OutOfMemory)?;
        let layout =
            Layout::from_size_align(actual_len, 4096).map_err(|_| HostError::OutOfMemory)?;
        // SAFETY: `actual_len >= 4096 > 0` and alignment 4096 is a valid power of two.
        let ptr = unsafe { alloc_zeroed(layout) };
        if ptr.is_null() {
            return Err(HostError::OutOfMemory);
        }
        let base = ptr.expose_provenance();
        Ok((Self { ptr, layout }, base, actual_len))
    }
}

impl Drop for OwnedRegion {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` was allocated with `alloc_zeroed(self.layout)` and is
        // deallocated exactly once when removed from `MockHost::regions`.
        unsafe { dealloc(self.ptr, self.layout) };
    }
}

pub struct MockHost {
    next_region_id: AtomicU64,
    alloc_calls: AtomicU64,
    map_ro_calls: AtomicU64,
    release_calls: AtomicU64,
    regions: Mutex<HashMap<RegionId, OwnedRegion>>,
    readonly_sources: Mutex<HashMap<u64, Vec<u8>>>,
    injected_alloc_err: Mutex<Option<HostError>>,
    injected_bad_region: Mutex<Option<HostRegion>>,
    /// Shared lock held by normal tests; exclusive lock held by tests that
    /// assert global `live_region_count() == 0` or inject transient host faults.
    test_gate: RwLock<()>,
}

impl MockHost {
    fn new() -> Self {
        Self {
            next_region_id: AtomicU64::new(1),
            alloc_calls: AtomicU64::new(0),
            map_ro_calls: AtomicU64::new(0),
            release_calls: AtomicU64::new(0),
            regions: Mutex::new(HashMap::new()),
            readonly_sources: Mutex::new(HashMap::new()),
            injected_alloc_err: Mutex::new(None),
            injected_bad_region: Mutex::new(None),
            test_gate: RwLock::new(()),
        }
    }

    pub fn shared_guard(&self) -> RwLockReadGuard<'_, ()> {
        self.test_gate.read().unwrap()
    }

    pub fn exclusive_guard(&self) -> RwLockWriteGuard<'_, ()> {
        self.test_gate.write().unwrap()
    }

    pub fn register_readonly_source(&self, source_id: u64, bytes: Vec<u8>) {
        self.readonly_sources
            .lock()
            .unwrap()
            .insert(source_id, bytes);
    }

    pub fn readonly_source_bytes(&self, source_id: u64) -> Option<Vec<u8>> {
        self.readonly_sources
            .lock()
            .unwrap()
            .get(&source_id)
            .cloned()
    }

    pub fn set_next_alloc_error(&self, err: Option<HostError>) {
        *self.injected_alloc_err.lock().unwrap() = err;
    }

    pub fn set_next_bad_region(&self, bad: Option<HostRegion>) {
        *self.injected_bad_region.lock().unwrap() = bad;
    }

    pub fn live_region_count(&self) -> usize {
        self.regions.lock().unwrap().len()
    }

    pub fn is_region_live(&self, id: RegionId) -> bool {
        self.regions.lock().unwrap().contains_key(&id)
    }

    pub fn alloc_calls(&self) -> u64 {
        self.alloc_calls.load(Ordering::SeqCst)
    }

    pub fn map_ro_calls(&self) -> u64 {
        self.map_ro_calls.load(Ordering::SeqCst)
    }

    pub fn release_calls(&self) -> u64 {
        self.release_calls.load(Ordering::SeqCst)
    }
}

impl MockHost {
    fn alloc_zeroed_region(&self, len: usize) -> Result<HostRegion, HostError> {
        self.alloc_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(err) = self.injected_alloc_err.lock().unwrap().take() {
            return Err(err);
        }
        if let Some(bad) = self.injected_bad_region.lock().unwrap().take() {
            return Ok(bad);
        }
        if len == 0 {
            return Err(HostError::InvalidArgument);
        }
        let (owned, base, actual_len) = OwnedRegion::alloc_zeroed_pages(len)?;
        let id = RegionId(self.next_region_id.fetch_add(1, Ordering::SeqCst));
        self.regions.lock().unwrap().insert(id, owned);
        Ok(HostRegion {
            id,
            base,
            len: actual_len,
        })
    }
}

impl Host for MockHost {
    fn page_size(&self) -> usize {
        4096
    }

    fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
        self.alloc_zeroed_region(len)
    }

    fn alloc_backing(&self, len: usize) -> Result<HostRegion, HostError> {
        self.alloc_zeroed_region(len)
    }

    fn map_readonly_private(
        &self,
        source_id: u64,
        offset: u64,
        len: usize,
    ) -> Result<HostRegion, HostError> {
        self.map_ro_calls.fetch_add(1, Ordering::SeqCst);
        if len == 0 {
            return Err(HostError::InvalidArgument);
        }
        let sources = self.readonly_sources.lock().unwrap();
        let src = sources.get(&source_id).ok_or(HostError::NotFound)?;
        let off = usize::try_from(offset).map_err(|_| HostError::InvalidArgument)?;
        let end = off.checked_add(len).ok_or(HostError::InvalidArgument)?;
        if end > src.len() {
            return Err(HostError::InvalidArgument);
        }

        let (owned, base, actual_len) = OwnedRegion::alloc_zeroed_pages(len)?;
        // SAFETY: `owned.ptr` is an exclusively owned allocation of `actual_len >= len`
        // bytes not yet published to any caller; `src[off..end]` has length `len` and
        // does not overlap `owned.ptr`.
        unsafe {
            core::ptr::copy_nonoverlapping(src[off..end].as_ptr(), owned.ptr, len);
        }
        drop(sources);

        let id = RegionId(self.next_region_id.fetch_add(1, Ordering::SeqCst));
        self.regions.lock().unwrap().insert(id, owned);
        Ok(HostRegion {
            id,
            base,
            len: actual_len,
        })
    }

    fn release_region(&self, region: RegionId) -> Result<(), HostError> {
        self.release_calls.fetch_add(1, Ordering::SeqCst);
        self.regions
            .lock()
            .unwrap()
            .remove(&region)
            .map(|_| ())
            .ok_or(HostError::NotFound)
    }

    fn discard_pages(
        &self,
        region: RegionId,
        _page_offset: usize,
        _page_count: usize,
    ) -> Result<(), HostError> {
        if self.regions.lock().unwrap().contains_key(&region) {
            Ok(())
        } else {
            Err(HostError::NotFound)
        }
    }

    fn dirty_pages(
        &self,
        _region: RegionId,
        _page_offset: usize,
        _page_count: usize,
        bitmap_out: &mut [u64],
    ) -> Result<usize, HostError> {
        bitmap_out.fill(0);
        Ok(0)
    }

    fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError> {
        for (idx, byte) in buf.iter_mut().enumerate() {
            *byte = (idx as u8).wrapping_mul(31).wrapping_add(17);
        }
        Ok(())
    }

    fn monotonic_nanos(&self) -> u64 {
        0
    }

    fn boottime_nanos(&self) -> u64 {
        0
    }

    fn realtime_nanos(&self) -> u64 {
        0
    }

    fn write_console(&self, _bytes: &[u8]) {}
}

static MOCK_HOST: OnceLock<MockHost> = OnceLock::new();

pub fn mock_host() -> &'static MockHost {
    let host_ref = MOCK_HOST.get_or_init(MockHost::new);
    let _ = init_host(host_ref);
    host_ref
}
