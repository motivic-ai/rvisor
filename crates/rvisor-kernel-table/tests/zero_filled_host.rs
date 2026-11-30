//! Chunks published without slot writes on a host whose `alloc_region` is
//! zero-filled (`Host::alloc_region_zero_filled`): every column reads as its
//! zero value, and a released-then-reused chunk still honours its raised
//! generation floor. Row types the crate does not certify as all-zero are
//! still written slot by slot.

use core::alloc::Layout;
use core::num::NonZeroU32;
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use rvisor_kernel_core::kind::Dentry;
use rvisor_kernel_core::{Host, HostError, HostRegion, LockLevel, RegionId, init_host};
use rvisor_kernel_table::{
    AtomicRow, ChainedHashTable, ChunkState, Plain, QuiescenceDomain, SparseRadixArray, Table,
    TableConfig, TableSet, define_plain, parse_base_layout,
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

static TAG_INITS: AtomicUsize = AtomicUsize::new(0);
static CELL_INITS: AtomicUsize = AtomicUsize::new(0);

/// All-zero bytes are not a `Tag`. The impl claims direct mapping; it cannot
/// hold the crate's seal, so nothing may believe it.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct Tag(NonZeroU32);

impl Plain for Tag {
    const DIRECT_MAP_COMPATIBLE: bool = true;

    fn zeroed() -> Self {
        TAG_INITS.fetch_add(1, Ordering::Relaxed);
        Tag(NonZeroU32::MIN)
    }

    fn write_plain(&self, dst: &mut [u8]) {
        dst.copy_from_slice(&self.0.get().to_le_bytes());
    }

    fn read_plain(src: &[u8]) -> Self {
        let raw = u32::from_le_bytes(src.try_into().unwrap());
        Tag(NonZeroU32::new(raw).unwrap_or(NonZeroU32::MIN))
    }
}

struct Cell {
    tag: NonZeroU32,
    value: AtomicU32,
}

impl AtomicRow for Cell {
    const PLAIN_SIZE: usize = 4;
    const DIRECT_MAP_COMPATIBLE: bool = true;

    fn new_zeroed() -> Self {
        CELL_INITS.fetch_add(1, Ordering::Relaxed);
        Cell {
            tag: NonZeroU32::MIN,
            value: AtomicU32::new(7),
        }
    }

    fn reset_atomic(&self) {
        self.value.store(7, Ordering::Relaxed);
    }

    fn snapshot_bytes(&self, dst: &mut [u8]) {
        dst.copy_from_slice(&self.value.load(Ordering::Acquire).to_le_bytes());
    }

    fn restore_bytes(&self, src: &[u8]) {
        self.value.store(
            u32::from_le_bytes(src.try_into().unwrap()),
            Ordering::Relaxed,
        );
    }
}

#[test]
fn rows_the_crate_does_not_certify_are_written_slot_by_slot() {
    const SLOTS: usize = 16;
    let _host = host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();
    let set = TableSet::new(Arc::clone(&domain));
    let table: Table<Dentry> = set.create_table(TableConfig {
        chunk_shift: 4,
        initial_generation: 0,
        magazine_shards: 1,
        release_empty_chunks: true,
    });
    let frozen = table.add_named_frozen_column::<Tag>("tag").unwrap();
    let cells = table.add_named_atomic_column::<Cell>("cell").unwrap();

    let h = table.alloc(&thread).unwrap();
    assert!(TAG_INITS.load(Ordering::Relaxed) >= SLOTS);
    assert!(CELL_INITS.load(Ordering::Relaxed) >= SLOTS);
    {
        let pin = thread.pin();
        assert_eq!(*frozen.get(&pin, &table, h).unwrap(), Tag(NonZeroU32::MIN));
        for index in 0..SLOTS as u32 {
            let cell = cells.get_pinned_by_index(&pin, index).unwrap();
            assert_eq!(cell.tag, NonZeroU32::MIN);
            assert_eq!(cell.value.load(Ordering::Acquire), 7);
        }
    }

    table.flush_for_snapshot(&mut thread);
    let image = table.dump_full().unwrap();
    let layout = parse_base_layout(&image).unwrap();
    let (offset, len) = layout.placement(0).unwrap().column_offsets[1];
    let dumped = &image[offset as usize..][..len as usize];
    let stride = core::mem::size_of::<Cell>();
    assert!(
        dumped[..SLOTS * stride]
            .chunks(stride)
            .all(|slot| slot[..4] == 7u32.to_le_bytes())
    );

    let sparse = SparseRadixArray::<Cell>::new(4);
    let before = CELL_INITS.load(Ordering::Relaxed);
    assert_eq!(
        sparse
            .get_or_alloc(5)
            .unwrap()
            .value
            .load(Ordering::Acquire),
        7
    );
    assert!(CELL_INITS.load(Ordering::Relaxed) >= before + SLOTS);
    let neighbour = sparse.get(6).unwrap();
    assert_eq!(neighbour.tag, NonZeroU32::MIN);
    assert_eq!(neighbour.value.load(Ordering::Acquire), 7);
}

#[test]
fn packed_chunk_slab_and_aborted_draft_rezero() {
    let _host = host();
    let domain = QuiescenceDomain::new();
    let thread = domain.register();
    let set = TableSet::new(Arc::clone(&domain));
    let table: Table<Dentry> = set.create_table(TableConfig {
        chunk_shift: 4,
        initial_generation: 0,
        magazine_shards: 1,
        release_empty_chunks: true,
    });
    let lock = table.add_padded_lock_column(LockLevel::DentryRow).unwrap();
    let atomic = table.add_atomic_column::<AtomicU64>().unwrap();
    let guarded = table.add_guarded_column::<Meta>(lock.domain()).unwrap();

    // Allocate a draft, dirty both atomic and guarded columns, then abort
    // without publishing. The next allocation reuses slot 0 (still gen 0) and
    // must observe cleanly zeroed columns.
    {
        let mut draft = table.alloc_draft(&thread).unwrap();
        assert_eq!(draft.index(), 0);
        atomic.init(&draft, |a| a.store(0xDEAD_BEEF, Ordering::Relaxed));
        guarded.init(
            &mut draft,
            Meta {
                ino: 42,
                mode: 0o644,
                nlink: 3,
            },
        );
        // Drop without calling `publish()`.
    }

    // All columns of chunk 0 share a single packed `HostRegion` slab at
    // distinct, page-aligned base addresses.
    let hdr_reg = table.header_chunk_region(0).unwrap();
    let lock_reg = lock.chunk_region(0).unwrap();
    let atom_reg = atomic.chunk_region(0).unwrap();
    let grd_reg = guarded.chunk_region(0).unwrap();
    assert_eq!(hdr_reg.id, lock_reg.id);
    assert_eq!(hdr_reg.id, atom_reg.id);
    assert_eq!(hdr_reg.id, grd_reg.id);
    assert_eq!(hdr_reg.base % 4096, 0);
    assert_eq!(lock_reg.base % 4096, 0);
    assert_eq!(atom_reg.base % 4096, 0);
    assert_eq!(grd_reg.base % 4096, 0);
    assert!(hdr_reg.base < lock_reg.base);
    assert!(lock_reg.base < atom_reg.base);
    assert!(atom_reg.base < grd_reg.base);

    // Re-allocate slot 0 and verify it is cleanly zeroed.
    let h = table.alloc(&thread).unwrap();
    assert_eq!(h.index, 0);
    assert_eq!(h.generation, 1);
    {
        let pin = thread.pin();
        assert_eq!(
            atomic.get(&pin, &table, h).unwrap().load(Ordering::Acquire),
            0
        );
    }
    let g = lock.read(&table, h).unwrap();
    assert_eq!(*g.read(&guarded), Meta::zeroed());

    // ChainedHashTable on a zero-filled host starts empty without eager writes.
    let hash = ChainedHashTable::<Dentry>::new(64, 4, LockLevel::MountTable).unwrap();
    let next_col = table
        .add_atomic_column::<rvisor_kernel_table::AtomicHandle<Dentry>>()
        .unwrap();
    let pin = thread.pin();
    assert!(
        hash.lookup(&pin, &table, &next_col, 12345, |_| true)
            .is_none()
    );
}
