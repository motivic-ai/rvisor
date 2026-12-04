#![forbid(unsafe_code)]
#![allow(dead_code)]

//! Shared mock guest futex memory helper for F7/S3 thread, futex, and STW tests.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use rvisor_kernel_core::LockLevel;
use rvisor_kernel_table::is_holding_lock_level;
use rvisor_kernel_task::{FutexMemError, GuestFutexMemory};

// ============================================================================
// Mock Non-Faulting Guest Futex Memory (100% safe Rust)
// ============================================================================

pub struct MockFutexMem {
    words: Mutex<HashMap<u64, Arc<AtomicU32>>>,
    /// Optional page-level residency gate (page_addr -> resident).
    non_resident_pages: Mutex<HashMap<u64, bool>>,
    /// If true, asserts `LockLevel::FutexBucket` is held during `load_u32_nonfaulting`.
    pub assert_bucket_lock_held: AtomicBool,
    pub would_fault_count: AtomicUsize,
}

impl MockFutexMem {
    pub fn new() -> Self {
        Self {
            words: Mutex::new(HashMap::new()),
            non_resident_pages: Mutex::new(HashMap::new()),
            assert_bucket_lock_held: AtomicBool::new(false),
            would_fault_count: AtomicUsize::new(0),
        }
    }

    pub fn write_u32(&self, uaddr: u64, val: u32) {
        assert_eq!(uaddr & 3, 0);
        let cell = self.cell_for(uaddr);
        cell.store(val, Ordering::SeqCst);
    }

    pub fn read_u32(&self, uaddr: u64) -> u32 {
        assert_eq!(uaddr & 3, 0);
        self.cell_for(uaddr).load(Ordering::SeqCst)
    }

    pub fn write_u64(&self, uaddr: u64, val: u64) {
        assert_eq!(uaddr & 7, 0);
        self.write_u32(uaddr, val as u32);
        self.write_u32(uaddr + 4, (val >> 32) as u32);
    }

    pub fn set_page_resident(&self, addr: u64, resident: bool) {
        let page = addr & !0xfff;
        self.non_resident_pages
            .lock()
            .unwrap()
            .insert(page, resident);
    }

    pub fn is_page_resident(&self, addr: u64) -> bool {
        let page = addr & !0xfff;
        self.non_resident_pages
            .lock()
            .unwrap()
            .get(&page)
            .copied()
            .unwrap_or(true)
    }

    pub fn cell_for(&self, uaddr: u64) -> Arc<AtomicU32> {
        let mut map = self.words.lock().unwrap();
        Arc::clone(
            map.entry(uaddr)
                .or_insert_with(|| Arc::new(AtomicU32::new(0))),
        )
    }
}

impl GuestFutexMemory for MockFutexMem {
    fn load_u32_nonfaulting(&self, uaddr: u64) -> Result<u32, FutexMemError> {
        if (uaddr & 3) != 0 {
            return Err(FutexMemError::Unaligned);
        }
        if self.assert_bucket_lock_held.load(Ordering::Acquire) {
            assert!(
                is_holding_lock_level(LockLevel::FutexBucket),
                "load_u32_nonfaulting expected LockLevel::FutexBucket held"
            );
        }
        if !self.is_page_resident(uaddr) {
            self.would_fault_count.fetch_add(1, Ordering::AcqRel);
            return Err(FutexMemError::WouldFault);
        }
        Ok(self.cell_for(uaddr).load(Ordering::Acquire))
    }

    fn cmpxchg_u32_nonfaulting(
        &self,
        uaddr: u64,
        expected: u32,
        desired: u32,
    ) -> Result<Result<u32, u32>, FutexMemError> {
        if (uaddr & 3) != 0 {
            return Err(FutexMemError::Unaligned);
        }
        if !self.is_page_resident(uaddr) {
            self.would_fault_count.fetch_add(1, Ordering::AcqRel);
            return Err(FutexMemError::WouldFault);
        }
        let cell = self.cell_for(uaddr);
        Ok(cell.compare_exchange(expected, desired, Ordering::AcqRel, Ordering::Acquire))
    }
}
