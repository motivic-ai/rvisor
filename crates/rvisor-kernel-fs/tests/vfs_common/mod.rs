#![forbid(unsafe_code)]
#![allow(dead_code)]

//! Shared Rule-H1 test host, VFS setup helper, and `MapBacking` for Package F1 VFS tests.

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::{Host, HostError, HostRegion, RegionId, init_host};
use rvisor_kernel_fs::{BackingEntry, FsBacking, MemFs, MountFlags, Vfs};
use rvisor_kernel_table::{Handle, QuiescenceDomain};
use std::cell::Cell;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Instant;

// ---------------------------------------------------------------------------
// 100% safe `#![forbid(unsafe_code)]` Rule-H1 TestHost with poison-byte fill
// ---------------------------------------------------------------------------

thread_local! {
    /// Net bytes allocated minus released by the current thread. The Host is process-global and
    /// `cargo test` runs the tests of this binary concurrently, so a test that asserts chunk
    /// release reads this per-thread counter instead of the shared `live_bytes` total.
    static THREAD_LIVE_BYTES: Cell<isize> = const { Cell::new(0) };
}

#[repr(C, align(4096))]
#[derive(Clone)]
struct AlignedPage([u8; 4096]);

pub struct SafeTestHost {
    next_id: AtomicU64,
    live_bytes: AtomicUsize,
    alloc_count: AtomicUsize,
    release_count: AtomicUsize,
    regions: Mutex<HashMap<RegionId, Box<[AlignedPage]>>>,
    start: Instant,
}

impl SafeTestHost {
    pub fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            live_bytes: AtomicUsize::new(0),
            alloc_count: AtomicUsize::new(0),
            release_count: AtomicUsize::new(0),
            regions: Mutex::new(HashMap::new()),
            start: Instant::now(),
        }
    }

    /// Net Host bytes allocated by the calling thread (see `THREAD_LIVE_BYTES`).
    pub fn thread_live_bytes(&self) -> isize {
        THREAD_LIVE_BYTES.with(Cell::get)
    }
}

impl Host for SafeTestHost {
    fn page_size(&self) -> usize {
        4096
    }

    fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
        if len == 0 {
            return Err(HostError::InvalidArgument);
        }
        let pages = len.div_ceil(4096);
        let actual_len = pages * 4096;
        // Poison freshly allocated pages with 0xA5 so uninitialized column reads fail loudly.
        let backing = vec![AlignedPage([0xA5u8; 4096]); pages].into_boxed_slice();
        let base = backing.as_ptr() as usize;
        let id = RegionId(self.next_id.fetch_add(1, Ordering::Relaxed));
        self.regions.lock().unwrap().insert(id, backing);
        self.alloc_count.fetch_add(1, Ordering::AcqRel);
        self.live_bytes.fetch_add(actual_len, Ordering::AcqRel);
        THREAD_LIVE_BYTES.with(|c| c.set(c.get() + actual_len as isize));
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
        _source_id: u64,
        _offset: u64,
        _len: usize,
    ) -> Result<HostRegion, HostError> {
        Err(HostError::Unsupported)
    }

    fn release_region(&self, region: RegionId) -> Result<(), HostError> {
        let removed = self
            .regions
            .lock()
            .unwrap()
            .remove(&region)
            .ok_or(HostError::NotFound)?;
        let len = removed.len() * 4096;
        self.release_count.fetch_add(1, Ordering::AcqRel);
        self.live_bytes.fetch_sub(len, Ordering::AcqRel);
        THREAD_LIVE_BYTES.with(|c| c.set(c.get() - len as isize));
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
        for (idx, byte) in buf.iter_mut().enumerate() {
            *byte = (idx as u8).wrapping_mul(31).wrapping_add(7);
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

pub fn test_host() -> &'static SafeTestHost {
    static HOST: OnceLock<SafeTestHost> = OnceLock::new();
    let h = HOST.get_or_init(SafeTestHost::new);
    let _ = init_host(h);
    h
}

/// Helper setting up a fresh `Vfs` mounted with a `MemFs` root and default root `FsContext`.
pub fn setup_vfs() -> (
    Arc<QuiescenceDomain>,
    Arc<Vfs>,
    MemFs,
    rvisor_kernel_table::RegisteredThread,
    Handle<rvisor_kernel_core::kind::FsContext>,
) {
    let _ = test_host();
    let domain = QuiescenceDomain::new();
    let thread = domain.register();
    let vfs = Vfs::new(Arc::clone(&domain)).unwrap();
    let root_mem = MemFs::new(Arc::clone(&domain), &thread, Arc::clone(vfs.mem_store())).unwrap();
    vfs.mount_root(&thread, root_mem.filesystem(), MountFlags::EMPTY)
        .unwrap();
    let ctx = vfs.create_root_fs_context(&thread, 0o022).unwrap();
    (domain, vfs, root_mem, thread, ctx)
}

pub struct MapBacking {
    /// Map `(parent_ino, name)` -> `BackingEntry`.
    pub entries: RwLock<HashMap<(u64, Vec<u8>), BackingEntry>>,
}

impl FsBacking for MapBacking {
    fn supports_lookup_miss(&self) -> bool {
        true
    }

    fn lookup(&self, parent_ino: u64, name: &[u8]) -> Result<Option<BackingEntry>, Errno> {
        Ok(self
            .entries
            .read()
            .unwrap()
            .get(&(parent_ino, name.to_vec()))
            .cloned())
    }
}
