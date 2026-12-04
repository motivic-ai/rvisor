#![allow(dead_code)]

//! Shared `#![forbid(unsafe_code)]` Rule-H1 `Host` implementation for `rvisor-kernel-net`
//! integration tests.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use rvisor_kernel_core::{Host, HostError, HostRegion, RegionId, init_host};

#[repr(C, align(4096))]
#[derive(Clone)]
struct AlignedPage([u8; 4096]);

pub struct TestHost {
    next_id: AtomicU64,
    next_source_id: AtomicU64,
    regions: Mutex<HashMap<RegionId, Box<[AlignedPage]>>>,
    sources: Mutex<HashMap<u64, Vec<u8>>>,
    map_private_calls: Mutex<HashMap<u64, usize>>,
    start: Instant,
}

impl TestHost {
    fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            next_source_id: AtomicU64::new(1),
            regions: Mutex::new(HashMap::new()),
            sources: Mutex::new(HashMap::new()),
            map_private_calls: Mutex::new(HashMap::new()),
            start: Instant::now(),
        }
    }

    pub fn register_source(&self, bytes: Vec<u8>) -> u64 {
        let id = self.next_source_id.fetch_add(1, Ordering::Relaxed);
        self.sources.lock().unwrap().insert(id, bytes);
        id
    }

    pub fn map_private_calls_for(&self, source_id: u64) -> usize {
        self.map_private_calls
            .lock()
            .unwrap()
            .get(&source_id)
            .copied()
            .unwrap_or(0)
    }
}

impl Host for TestHost {
    fn page_size(&self) -> usize {
        4096
    }

    fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
        if len == 0 {
            return Err(HostError::InvalidArgument);
        }
        let pages = len.div_ceil(4096);
        let actual_len = pages * 4096;
        let backing = vec![AlignedPage([0u8; 4096]); pages].into_boxed_slice();
        let base = backing.as_ptr() as usize;
        let id = RegionId(self.next_id.fetch_add(1, Ordering::Relaxed));
        self.regions.lock().unwrap().insert(id, backing);
        Ok(HostRegion {
            id,
            base,
            len: actual_len,
        })
    }

    fn alloc_backing(&self, len: usize) -> Result<HostRegion, HostError> {
        self.alloc_region(len)
    }

    fn map_readonly_private(
        &self,
        source_id: u64,
        offset: u64,
        len: usize,
    ) -> Result<HostRegion, HostError> {
        if len == 0 || !offset.is_multiple_of(4096) {
            return Err(HostError::InvalidArgument);
        }
        let sources = self.sources.lock().unwrap();
        let src = sources.get(&source_id).ok_or(HostError::NotFound)?;
        let start = usize::try_from(offset).map_err(|_| HostError::InvalidArgument)?;
        let end = start.checked_add(len).ok_or(HostError::InvalidArgument)?;
        if end > src.len() {
            return Err(HostError::InvalidArgument);
        }

        let pages = len.div_ceil(4096);
        let actual_len = pages * 4096;
        let mut backing = vec![AlignedPage([0u8; 4096]); pages].into_boxed_slice();
        let slice = &src[start..end];
        for (page_idx, chunk) in slice.chunks(4096).enumerate() {
            backing[page_idx].0[..chunk.len()].copy_from_slice(chunk);
        }
        drop(sources);

        let base = backing.as_ptr() as usize;
        let id = RegionId(self.next_id.fetch_add(1, Ordering::Relaxed));
        self.regions.lock().unwrap().insert(id, backing);
        *self
            .map_private_calls
            .lock()
            .unwrap()
            .entry(source_id)
            .or_insert(0) += 1;

        Ok(HostRegion {
            id,
            base,
            len: actual_len,
        })
    }

    fn release_region(&self, region: RegionId) -> Result<(), HostError> {
        self.regions
            .lock()
            .unwrap()
            .remove(&region)
            .ok_or(HostError::NotFound)?;
        Ok(())
    }

    fn discard_pages(
        &self,
        _region: RegionId,
        _page_offset: usize,
        _page_count: usize,
    ) -> Result<(), HostError> {
        Ok(())
    }

    fn dirty_pages(
        &self,
        _region: RegionId,
        _page_offset: usize,
        _page_count: usize,
        _bitmap_out: &mut [u64],
    ) -> Result<usize, HostError> {
        Err(HostError::Unsupported)
    }

    fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError> {
        for (idx, b) in buf.iter_mut().enumerate() {
            *b = (idx as u8).wrapping_mul(17).wrapping_add(3);
        }
        Ok(())
    }

    fn monotonic_nanos(&self) -> u64 {
        self.start.elapsed().as_nanos() as u64
    }

    fn boottime_nanos(&self) -> u64 {
        self.monotonic_nanos()
    }

    fn realtime_nanos(&self) -> u64 {
        1_750_000_000_000_000_000u64.saturating_add(self.monotonic_nanos())
    }

    fn write_console(&self, _bytes: &[u8]) {}
}

pub fn test_host() -> &'static TestHost {
    static HOST: OnceLock<TestHost> = OnceLock::new();
    let h = HOST.get_or_init(TestHost::new);
    let _ = init_host(h);
    h
}

pub fn ensure_test_host() {
    let _ = test_host();
}
