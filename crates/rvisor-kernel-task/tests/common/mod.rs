#![allow(dead_code)]

//! Safe (`#![forbid(unsafe_code)]`) Rule-H1 mock [`Host`] for `rvisor-kernel-task`
//! integration and acceptance tests.

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use rvisor_kernel_core::{Host, HostError, HostRegion, RegionId, init_host};

/// 4 KiB page-aligned backing block allocated in 100% safe Rust.
#[repr(C, align(4096))]
#[derive(Copy, Clone)]
struct AlignedPage([u8; 4096]);

pub struct TestHost {
    page_size: usize,
    poison_byte: u8,
    next_id: AtomicU64,
    alloc_count: AtomicUsize,
    release_count: AtomicUsize,
    live_bytes: AtomicUsize,
    regions: Mutex<HashMap<RegionId, Vec<AlignedPage>>>,
    start: Instant,
    monotonic_base_ns: AtomicU64,
    realtime_base_ns: AtomicU64,
    monotonic_reads: AtomicU64,
    realtime_reads: AtomicU64,
}

impl TestHost {
    fn new(poison_byte: u8) -> Self {
        Self {
            page_size: 4096,
            poison_byte,
            next_id: AtomicU64::new(1),
            alloc_count: AtomicUsize::new(0),
            release_count: AtomicUsize::new(0),
            live_bytes: AtomicUsize::new(0),
            regions: Mutex::new(HashMap::new()),
            start: Instant::now(),
            // Non-zero base proves callers read through Host rather than raw Instant::now().
            monotonic_base_ns: AtomicU64::new(10_000_000_000),
            realtime_base_ns: AtomicU64::new(1_700_000_000_000_000_000),
            monotonic_reads: AtomicU64::new(0),
            realtime_reads: AtomicU64::new(0),
        }
    }

    pub fn monotonic_reads(&self) -> u64 {
        self.monotonic_reads.load(Ordering::Acquire)
    }

    pub fn realtime_reads(&self) -> u64 {
        self.realtime_reads.load(Ordering::Acquire)
    }

    pub fn advance_realtime_nanos(&self, delta_ns: u64) {
        self.realtime_base_ns.fetch_add(delta_ns, Ordering::AcqRel);
    }

    pub fn live_bytes(&self) -> usize {
        self.live_bytes.load(Ordering::Acquire)
    }

    pub fn alloc_count(&self) -> usize {
        self.alloc_count.load(Ordering::Acquire)
    }

    pub fn release_count(&self) -> usize {
        self.release_count.load(Ordering::Acquire)
    }
}

impl Host for TestHost {
    fn page_size(&self) -> usize {
        self.page_size
    }

    fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
        if len == 0 {
            return Err(HostError::InvalidArgument);
        }
        let num_pages = len.div_ceil(self.page_size);
        let aligned_len = num_pages * self.page_size;
        // Fill with non-zero poison byte to prove clean slot initialization.
        let mut backing = vec![AlignedPage([self.poison_byte; 4096]); num_pages];
        let base = backing.as_mut_ptr() as usize;
        let id = RegionId(self.next_id.fetch_add(1, Ordering::Relaxed));
        self.regions.lock().unwrap().insert(id, backing);
        self.alloc_count.fetch_add(1, Ordering::AcqRel);
        self.live_bytes.fetch_add(aligned_len, Ordering::AcqRel);
        Ok(HostRegion {
            id,
            base,
            len: aligned_len,
        })
    }

    fn alloc_backing(&self, len: usize) -> Result<HostRegion, HostError> {
        self.alloc_region(len)
    }

    fn map_readonly_private(
        &self,
        _source_id: u64,
        _offset: u64,
        _len: usize,
    ) -> Result<HostRegion, HostError> {
        Err(HostError::Unsupported)
    }

    fn release_region(&self, region: RegionId) -> Result<(), HostError> {
        let backing = self
            .regions
            .lock()
            .unwrap()
            .remove(&region)
            .ok_or(HostError::NotFound)?;
        let len = backing.len() * self.page_size;
        self.release_count.fetch_add(1, Ordering::AcqRel);
        self.live_bytes.fetch_sub(len, Ordering::AcqRel);
        drop(backing);
        Ok(())
    }

    fn discard_pages(
        &self,
        _region: RegionId,
        _page_offset: usize,
        _page_count: usize,
    ) -> Result<(), HostError> {
        Err(HostError::Unsupported)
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
        buf.fill(0x5A);
        Ok(())
    }

    fn monotonic_nanos(&self) -> u64 {
        self.monotonic_reads.fetch_add(1, Ordering::Relaxed);
        self.monotonic_base_ns
            .load(Ordering::Acquire)
            .saturating_add(self.start.elapsed().as_nanos() as u64)
    }

    fn boottime_nanos(&self) -> u64 {
        self.monotonic_nanos()
    }

    fn realtime_nanos(&self) -> u64 {
        self.realtime_reads.fetch_add(1, Ordering::Relaxed);
        self.realtime_base_ns
            .load(Ordering::Acquire)
            .saturating_add(self.start.elapsed().as_nanos() as u64)
    }

    fn write_console(&self, _bytes: &[u8]) {}
}

pub fn test_host() -> &'static TestHost {
    static HOST: OnceLock<&'static TestHost> = OnceLock::new();
    HOST.get_or_init(|| {
        let h: &'static TestHost = Box::leak(Box::new(TestHost::new(0xA5)));
        let _ = init_host(h);
        h
    })
}
