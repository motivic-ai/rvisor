//! Chunks published without slot writes on a host whose `alloc_region` is
//! zero-filled (`Host::alloc_region_zero_filled`): every column reads as its
//! zero value, and a released-then-reused chunk still honours its raised
//! generation floor.

use core::alloc::Layout;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use rvisor_kernel_core::kind::Dentry;
use rvisor_kernel_core::{Host, HostError, HostRegion, LockLevel, RegionId, init_host};
use rvisor_kernel_table::{
    ChunkState, Plain, QuiescenceDomain, Table, TableConfig, TableSet, define_plain,
};

struct ZeroHost {
    next_id: AtomicU64,
    regions: Mutex<HashMap<RegionId, (usize, Layout)>>,
    allocs: AtomicUsize,
    releases: AtomicUsize,
    start: Instant,
}

impl Host for ZeroHost {
    fn page_size(&self) -> usize {
        4096
    }

    fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
        let len = len.max(1).div_ceil(4096) * 4096;
        let layout = Layout::from_size_align(len, 4096).map_err(|_| HostError::InvalidArgument)?;
        // SAFETY: non-zero size, power-of-two alignment.
        let ptr = unsafe { std::alloc::alloc_zeroed(layout) };
        if ptr.is_null() {
            return Err(HostError::OutOfMemory);
        }
        let id = RegionId(self.next_id.fetch_add(1, Ordering::Relaxed));
        self.regions
            .lock()
            .unwrap()
            .insert(id, (ptr as usize, layout));
        self.allocs.fetch_add(1, Ordering::Relaxed);
        Ok(HostRegion {
            id,
            base: ptr as usize,
            len,
        })
    }

    fn alloc_region_zero_filled(&self) -> bool {
        true
    }

    fn alloc_backing(&self, len: usize) -> Result<HostRegion, HostError> {
        self.alloc_region(len)
    }

    fn map_readonly_private(&self, _: u64, _: u64, _: usize) -> Result<HostRegion, HostError> {
        Err(HostError::Unsupported)
    }

    fn release_region(&self, region: RegionId) -> Result<(), HostError> {
        let (ptr, layout) = self
            .regions
            .lock()
            .unwrap()
            .remove(&region)
            .ok_or(HostError::NotFound)?;
        self.releases.fetch_add(1, Ordering::Relaxed);
        // SAFETY: allocated above with this layout.
        unsafe { std::alloc::dealloc(ptr as *mut u8, layout) };
        Ok(())
    }

    fn discard_pages(&self, _: RegionId, _: usize, _: usize) -> Result<(), HostError> {
        Err(HostError::Unsupported)
    }

    fn dirty_pages(
        &self,
        _: RegionId,
        _: usize,
        _: usize,
        _: &mut [u64],
    ) -> Result<usize, HostError> {
        Err(HostError::Unsupported)
    }

    fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError> {
        buf.fill(7);
        Ok(())
    }

    fn monotonic_nanos(&self) -> u64 {
        self.start.elapsed().as_nanos() as u64
    }

    fn boottime_nanos(&self) -> u64 {
        self.monotonic_nanos()
    }

    fn realtime_nanos(&self) -> u64 {
        self.monotonic_nanos()
    }

    fn write_console(&self, _: &[u8]) {}
}

fn host() -> &'static ZeroHost {
    static HOST: OnceLock<&'static ZeroHost> = OnceLock::new();
    HOST.get_or_init(|| {
        let h: &'static ZeroHost = Box::leak(Box::new(ZeroHost {
            next_id: AtomicU64::new(1),
            regions: Mutex::new(HashMap::new()),
            allocs: AtomicUsize::new(0),
            releases: AtomicUsize::new(0),
            start: Instant::now(),
        }));
        init_host(h).expect("first host");
        h
    })
}

define_plain! {
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    struct Meta {
        ino: u64,
        mode: u32,
        nlink: u32,
    }
}

#[test]
fn zero_filled_chunks_read_zero_and_reused_chunks_keep_generation_floor() {
    let host = host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();
    let set = TableSet::new(Arc::clone(&domain));
    let table: Table<Dentry> = set.create_table(TableConfig {
        chunk_shift: 4,
        initial_generation: 0,
        magazine_shards: 1,
        release_empty_chunks: true,
    });
    let lock = table.add_padded_lock_column(LockLevel::DentryRow).unwrap();
    let small_lock = table.add_lock_column(LockLevel::FileContent).unwrap();
    let atomic = table.add_atomic_column::<AtomicU64>().unwrap();
    let guarded = table.add_guarded_column::<Meta>(lock.domain()).unwrap();
    let frozen = table.add_frozen_column::<Meta>().unwrap();

    let allocs_before = host.allocs.load(Ordering::Relaxed);
    let mut rows = Vec::new();
    for i in 0..20u64 {
        let h = table.alloc(&thread).unwrap();
        {
            let pin = thread.pin();
            let a = atomic.get(&pin, &table, h).unwrap();
            assert_eq!(a.load(Ordering::Acquire), 0);
            a.store(100 + i, Ordering::Release);
            assert_eq!(*frozen.get(&pin, &table, h).unwrap(), Meta::zeroed());
        }
        {
            let mut g = lock.write(&table, h).unwrap();
            assert_eq!(*g.read(&guarded), Meta::zeroed());
            g.write(&guarded).ino = i;
        }
        drop(small_lock.write(&table, h).unwrap());
        rows.push(h);
    }
    assert!(host.allocs.load(Ordering::Relaxed) > allocs_before);
    assert_eq!(table.chunk_directory()[1].state, ChunkState::Present);

    let releases_before = host.releases.load(Ordering::Relaxed);
    for &h in &rows {
        assert!(table.free(&thread, h));
    }
    table.flush_for_snapshot(&mut thread);
    assert!(host.releases.load(Ordering::Relaxed) > releases_before);
    let floor = table.chunk_directory()[0].gen_floor;
    assert!(floor >= 2);

    let h = table.alloc(&thread).unwrap();
    assert_eq!(h.index, 0);
    assert!(h.generation > rows[0].generation && h.generation > floor);
    assert!(!table.is_live(rows[0]));
    {
        let pin = thread.pin();
        assert_eq!(
            atomic.get(&pin, &table, h).unwrap().load(Ordering::Acquire),
            0
        );
    }
    let g = lock.read(&table, h).unwrap();
    assert_eq!(*g.read(&guarded), Meta::zeroed());
}
