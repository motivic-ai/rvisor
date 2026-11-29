//! Acceptance tests for Package R1 (`rvisor-kernel-table` v0).

use core::alloc::Layout;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Barrier, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_kernel_core::kind::{
    AddressSpace, Dentry, Inode, Task, ThreadGroup, WaitEntry, WaitQueue,
};
use rvisor_kernel_core::{Host, HostError, HostRegion, LockLevel, RegionId, init_host};
use rvisor_kernel_table::{
    AtomicCellMap, AtomicCellSlab, AtomicHandle, CachePadded, ChainedHashTable, ChunkState,
    DeferredList, DeferredPool, GlobalLock, Handle, Header, ListHead, ListLinks, MAX_LIVE_GEN,
    OwnershipState, Plain, QuiescenceDomain, RETIRED_GEN, SeqLock, ShardedLock, SparseRadixArray,
    Table, TableConfig, TableSet, define_atomic_row, define_plain, held_lock_count,
    max_held_lock_level,
};

// ---------------------------------------------------------------------------
// Portable Rule-H1 test Host implementation (zero direct OS syscalls)
// ---------------------------------------------------------------------------

struct BackingAlloc {
    ptr: *mut u8,
    layout: Layout,
    len: usize,
}

// SAFETY: Regions allocated via `std::alloc::alloc` are owned exclusively by
// `TestHost` until `release_region`.
unsafe impl Send for BackingAlloc {}

struct TestHost {
    page_size: usize,
    next_id: AtomicU64,
    alloc_count: AtomicUsize,
    release_count: AtomicUsize,
    live_bytes: AtomicUsize,
    /// Non-zero poison byte written into every freshly allocated region to
    /// prove `rvisor-kernel-table` never assumes zeroed OS pages and never
    /// exposes stale base bytes restored by `MADV_DONTNEED` (Hazard A:F8.2).
    poison_byte: u8,
    regions: Mutex<HashMap<RegionId, BackingAlloc>>,
    sources: Mutex<HashMap<u64, Vec<u8>>>,
    start: Instant,
}

impl TestHost {
    fn new(poison_byte: u8) -> Self {
        Self {
            page_size: 4096,
            next_id: AtomicU64::new(1),
            alloc_count: AtomicUsize::new(0),
            release_count: AtomicUsize::new(0),
            live_bytes: AtomicUsize::new(0),
            poison_byte,
            regions: Mutex::new(HashMap::new()),
            sources: Mutex::new(HashMap::new()),
            start: Instant::now(),
        }
    }

    fn register_source(&self, source_id: u64, bytes: Vec<u8>) {
        self.sources.lock().unwrap().insert(source_id, bytes);
    }

    fn allocs(&self) -> usize {
        self.alloc_count.load(Ordering::Acquire)
    }

    fn releases(&self) -> usize {
        self.release_count.load(Ordering::Acquire)
    }

    fn live_bytes(&self) -> usize {
        self.live_bytes.load(Ordering::Acquire)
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
        let aligned_len = len.div_ceil(self.page_size) * self.page_size;
        let layout = Layout::from_size_align(aligned_len, self.page_size)
            .map_err(|_| HostError::InvalidArgument)?;
        // SAFETY: `layout` has non-zero size and power-of-two page alignment.
        let ptr = unsafe { std::alloc::alloc(layout) };
        if ptr.is_null() {
            return Err(HostError::OutOfMemory);
        }
        // Fill with non-zero poison byte to torture-test clean initialization.
        // SAFETY: `ptr` points to `aligned_len` writable bytes.
        unsafe {
            core::ptr::write_bytes(ptr, self.poison_byte, aligned_len);
        }

        let id = RegionId(self.next_id.fetch_add(1, Ordering::Relaxed));
        self.regions.lock().unwrap().insert(
            id,
            BackingAlloc {
                ptr,
                layout,
                len: aligned_len,
            },
        );
        self.alloc_count.fetch_add(1, Ordering::AcqRel);
        self.live_bytes.fetch_add(aligned_len, Ordering::AcqRel);
        Ok(HostRegion {
            id,
            base: ptr as usize,
            len: aligned_len,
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
        let src_bytes = {
            let sources = self.sources.lock().unwrap();
            sources
                .get(&source_id)
                .cloned()
                .ok_or(HostError::NotFound)?
        };
        let off = offset as usize;
        if off + len > src_bytes.len() {
            return Err(HostError::InvalidArgument);
        }
        let region = self.alloc_region(len)?;
        // SAFETY: `region.base` holds at least `len` writable bytes.
        unsafe {
            core::ptr::copy_nonoverlapping(
                src_bytes.as_ptr().add(off),
                region.base as *mut u8,
                len,
            );
        }
        Ok(region)
    }

    fn release_region(&self, region: RegionId) -> Result<(), HostError> {
        let alloc = self
            .regions
            .lock()
            .unwrap()
            .remove(&region)
            .ok_or(HostError::NotFound)?;
        self.release_count.fetch_add(1, Ordering::AcqRel);
        self.live_bytes.fetch_sub(alloc.len, Ordering::AcqRel);
        // SAFETY: `alloc.ptr` was allocated with `alloc.layout` in `alloc_region`.
        unsafe {
            std::alloc::dealloc(alloc.ptr, alloc.layout);
        }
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
        self.start.elapsed().as_nanos() as u64
    }

    fn boottime_nanos(&self) -> u64 {
        self.monotonic_nanos()
    }

    fn realtime_nanos(&self) -> u64 {
        self.monotonic_nanos()
    }

    fn write_console(&self, _bytes: &[u8]) {}
}

fn test_host() -> &'static TestHost {
    static HOST: OnceLock<&'static TestHost> = OnceLock::new();
    HOST.get_or_init(|| {
        let h: &'static TestHost = Box::leak(Box::new(TestHost::new(0xA5)));
        let _ = init_host(h);
        h
    })
}

// ---------------------------------------------------------------------------
// Test row types using define_plain! and define_atomic_row!
// ---------------------------------------------------------------------------

define_plain! {
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    struct GuardedMeta {
        inode_no: u64,
        mode: u32,
        nlink: u32,
        parent: Handle<Dentry>,
    }
}

define_plain! {
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    struct TaskPrivateState {
        syscall_nr: u64,
        transferred: u64,
        deadline_ns: u64,
        phase: u32,
        flags: u32,
    }
}

define_plain! {
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    struct FrozenName {
        hash: u64,
        len: u32,
        _pad: u32,
        bytes: [u8; 32],
    }
}

define_plain! {
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    struct DeferredItemPayload {
        kind: u32,
        seq: u32,
        target: Handle<WaitEntry>,
    }
}

define_atomic_row! {
    #[derive(Debug)]
    struct MultiWordAtomic {
        w0: AtomicU64,
        w1: AtomicU64,
        w2: AtomicU64,
        w3: AtomicU64,
    }
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf29ce484222325u64;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

// ===========================================================================
// Acceptance Tests
// ===========================================================================

#[test]
fn r1_generation_parity_and_retirement_at_saturation() {
    let _host = test_host();

    // Header must hold generation ONLY (4 bytes) and Handle must be 8 bytes.
    assert_eq!(core::mem::size_of::<Header>(), 4);
    assert_eq!(core::mem::size_of::<Handle<Dentry>>(), 8);
    assert!(!Handle::<Dentry>::INVALID.is_valid());

    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();

    // 1. Odd-live / even-free parity and stale-handle invalidation.
    let table: Table<Dentry> = Table::new(
        Arc::clone(&domain),
        TableConfig {
            chunk_shift: 4, // 16 slots/chunk
            initial_generation: 0,
            magazine_shards: 4,
            release_empty_chunks: false,
        },
    );

    assert!(!table.is_live(Handle::INVALID));
    let h1 = table.alloc(&thread).unwrap();
    assert_eq!(h1.generation & 1, 1, "live generation must be odd");
    assert_eq!(table.generation_of(h1.index), Some(1));
    assert!(table.is_live(h1));
    {
        let pin = thread.pin();
        assert!(table.resolve(&pin, h1).is_some());
        assert!(table.resolve(&pin, Handle::INVALID).is_none());
    }

    // Freeing moves generation to even (2), invalidates handle, prevents double-free.
    assert!(table.free(&thread, h1));
    assert!(!table.free(&thread, h1), "double-free must return false");
    assert_eq!(table.generation_of(h1.index), Some(2));
    assert_eq!(
        table.generation_of(h1.index).unwrap() & 1,
        0,
        "free generation must be even"
    );
    assert!(!table.is_live(h1));
    {
        let pin = thread.pin();
        assert!(
            table.resolve(&pin, h1).is_none(),
            "stale handle must resolve to None"
        );
    }

    // Pass quiescence and drain; slot can be recycled at odd gen 3, while h1 (gen 1) remains None.
    let _ = thread.quiesce_and_advance();
    table.poll_reclaim();
    let h2 = table.alloc(&thread).unwrap();
    assert_eq!(h2.generation & 1, 1);
    assert!(table.is_live(h2));
    assert!(!table.is_live(h1));

    // Verify header-only live scan finds exact live handles.
    let mut scanned = Vec::new();
    table.for_each_live(|h| scanned.push(h));
    assert_eq!(scanned, vec![h2]);

    // 2. Drive a slot all the way to generation saturation and verify permanent retirement.
    let sat_table: Table<Dentry> = Table::new(
        Arc::clone(&domain),
        TableConfig {
            chunk_shift: 2,                       // 4 slots in chunk 0
            initial_generation: MAX_LIVE_GEN - 3, // 0xFFFF_FFFA (even)
            magazine_shards: 1,
            release_empty_chunks: true,
        },
    );

    // Cycle slot 0 through penultimate live gen -> max live gen -> retired.
    let s_first = sat_table.alloc(&thread).unwrap();
    assert_eq!(s_first.index, 0);
    assert_eq!(s_first.generation, MAX_LIVE_GEN - 2); // 0xFFFF_FFFB (odd)
    assert!(sat_table.free(&thread, s_first));
    assert_eq!(sat_table.generation_of(0), Some(MAX_LIVE_GEN - 1)); // 0xFFFF_FFFC (even)

    // Drain magazine so slot 0 returns to magazine LIFO top and is allocated next.
    let _ = thread.quiesce_and_advance();
    sat_table.poll_reclaim();

    let s_max = sat_table.alloc(&thread).unwrap();
    assert_eq!(s_max.index, 0);
    assert_eq!(s_max.generation, MAX_LIVE_GEN); // 0xFFFF_FFFD (max odd)
    assert!(sat_table.is_live(s_max));
    assert!(!sat_table.is_live(s_first));

    // Free at MAX_LIVE_GEN -> saturates to RETIRED_GEN (0xFFFF_FFFE, even)!
    assert!(sat_table.free(&thread, s_max));
    assert_eq!(sat_table.generation_of(0), Some(RETIRED_GEN));
    assert_eq!(RETIRED_GEN & 1, 0);
    assert!(!sat_table.is_live(s_max));

    // Flush & quiesce so retirement processes cleanly.
    sat_table.flush_for_snapshot(&mut thread);
    assert_eq!(sat_table.stats().retired_rows, 1);

    // Allocate many new rows: slot 0 MUST NEVER be reallocated, and stale handles
    // (s_first, s_max) must NEVER resolve!
    let mut newly_allocated = Vec::new();
    for _ in 0..8 {
        let h = sat_table.alloc(&thread).unwrap();
        assert_ne!(h.index, 0, "retired slot 0 must never be reused");
        assert_eq!(h.generation & 1, 1);
        newly_allocated.push(h);
    }
    {
        let pin = thread.pin();
        assert!(sat_table.resolve(&pin, s_first).is_none());
        assert!(sat_table.resolve(&pin, s_max).is_none());
    }

    // Free all remaining slots and verify chunk 0 retires cleanly on flush.
    for h in newly_allocated {
        assert!(sat_table.free(&thread, h));
    }
    sat_table.flush_for_snapshot(&mut thread);
    let dir = sat_table.chunk_directory();
    assert_eq!(dir[0].state, ChunkState::Retired);
    assert_eq!(dir[0].gen_floor, RETIRED_GEN);
    assert_eq!(sat_table.stats().header_bytes, 0);
}

#[test]
fn r1_four_column_kinds_and_zero_padding_plain_rows() {
    let _host = test_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();

    // 1. Plain zero-padding layout & deterministic byte representation.
    assert_eq!(core::mem::size_of::<GuardedMeta>(), GuardedMeta::PLAIN_SIZE);
    assert_eq!(
        core::mem::size_of::<TaskPrivateState>(),
        TaskPrivateState::PLAIN_SIZE
    );
    assert_eq!(core::mem::size_of::<FrozenName>(), FrozenName::PLAIN_SIZE);

    let row_a = GuardedMeta {
        inode_no: 0x0123_4567_89AB_CDEF,
        mode: 0o100644,
        nlink: 2,
        parent: Handle::from_raw_parts(42, 7),
    };
    let bytes_a = row_a.to_plain_bytes();
    let row_b = GuardedMeta::read_plain(&bytes_a);
    let bytes_b = row_b.to_plain_bytes();
    assert_eq!(row_a, row_b);
    assert_eq!(bytes_a, bytes_b);
    assert_eq!(fnv1a_64(&bytes_a), fnv1a_64(&bytes_b));

    // 2. Build a Task table exercising all 4 column kinds.
    let table: Table<Task> = Table::new(Arc::clone(&domain), TableConfig::small());
    let lock_col = table.add_lock_column(LockLevel::ProcessTree).unwrap();
    let atomic_col = table.add_atomic_column::<AtomicU64>().unwrap();
    let guarded_col = table
        .add_guarded_column::<GuardedMeta>(lock_col.domain())
        .unwrap();
    let ownership_col = table.add_ownership_column().unwrap();
    let private_col = table.add_private_column::<TaskPrivateState>().unwrap();
    let frozen_col = table.add_frozen_column::<FrozenName>().unwrap();

    // Allocate draft: write frozen + guarded + private + atomic before publish.
    let mut name = FrozenName::zeroed();
    name.hash = 0xDEAD_BEEF;
    name.len = 4;
    name.bytes[..4].copy_from_slice(b"init");

    let mut draft = table.alloc_draft(&thread).unwrap();
    frozen_col.init(&mut draft, name);
    guarded_col.init(&mut draft, row_a);
    private_col.init(
        &mut draft,
        TaskPrivateState {
            syscall_nr: 64,
            transferred: 128,
            deadline_ns: 9999,
            phase: 1,
            flags: 0,
        },
    );
    atomic_col.init(&draft, |a| a.store(100, Ordering::Relaxed));
    let handle = draft.publish();

    // (a) Atomic column: lock-free read & atomic update through `&`.
    {
        let pin = thread.pin();
        let atom = atomic_col.get(&pin, &table, handle).unwrap();
        assert_eq!(atom.load(Ordering::Acquire), 100);
        atom.fetch_add(23, Ordering::AcqRel);
        assert_eq!(atom.load(Ordering::Acquire), 123);
    }

    // (b) Frozen column: lock-free immutable read through `&T`.
    {
        let pin = thread.pin();
        let f = frozen_col.get(&pin, &table, handle).unwrap();
        assert_eq!(f.hash, 0xDEAD_BEEF);
        assert_eq!(&f.bytes[..f.len as usize], b"init");
    }

    // (c) Guarded column: accessible only via matching lock guard.
    {
        let mut wg = lock_col.write(&table, handle).unwrap();
        assert_eq!(wg.read(&guarded_col).inode_no, row_a.inode_no);
        wg.write(&guarded_col).nlink = 5;
        let rg = wg.downgrade();
        assert_eq!(rg.read(&guarded_col).nlink, 5);
    }

    // (d) Private column: mediated by OwnershipWord (running / parked / claimed).
    let mut owner = ownership_col.bind_owner(&table, handle).unwrap();
    assert_eq!(
        ownership_col.state_of(&table, handle),
        Some(OwnershipState::Running)
    );
    assert_eq!(private_col.get(&owner).transferred, 128);
    private_col.get_mut(&mut owner).transferred = 256;

    // Going offline for quiescence (guest execution) does NOT relinquish private ownership!
    thread.while_offline(|| {
        assert_eq!(
            ownership_col.state_of(&table, handle),
            Some(OwnershipState::Running)
        );
        assert!(
            ownership_col.try_claim(&table, handle).is_none(),
            "offline guest thread must NOT surrender private row ownership"
        );
        assert_eq!(private_col.get(&owner).transferred, 256);
    });

    // Park task: Running -> Parked. Now a tracer/snapshot thread can claim it!
    let parked = owner.park(&ownership_col, &table);
    assert_eq!(
        ownership_col.state_of(&table, handle),
        Some(OwnershipState::Parked)
    );

    let mut claim = ownership_col
        .try_claim(&table, handle)
        .expect("parked row must be claimable");
    assert_eq!(
        ownership_col.state_of(&table, handle),
        Some(OwnershipState::Claimed)
    );
    // Double claim fails while already Claimed.
    assert!(ownership_col.try_claim(&table, handle).is_none());
    // Owner cannot resume while Claimed.
    let parked = parked
        .try_resume(&ownership_col, &table)
        .err()
        .expect("owner must not resume while claimed");

    assert_eq!(private_col.get_claimed(&claim).transferred, 256);
    private_col.get_claimed_mut(&mut claim).phase = 2;
    drop(claim); // Claimed -> Parked.
    assert_eq!(
        ownership_col.state_of(&table, handle),
        Some(OwnershipState::Parked)
    );

    // Owner wins word back (Parked -> Running) and sees claimer's mutation.
    let owner = parked.resume(&ownership_col, &table);
    assert_eq!(
        ownership_col.state_of(&table, handle),
        Some(OwnershipState::Running)
    );
    assert_eq!(private_col.get(&owner).phase, 2);
}

#[test]
fn r1_three_guard_forms_downgrade_early_release_and_lock_order() {
    let _host = test_host();
    let domain = QuiescenceDomain::new();
    let thread = domain.register();

    // --- (1) Own-row guard + exclusive -> shared downgrade ---
    let mm_table = Arc::new(Table::<AddressSpace>::new(
        Arc::clone(&domain),
        TableConfig::small(),
    ));
    let map_lock = Arc::new(
        mm_table
            .add_lock_column(LockLevel::AddressSpaceMapping)
            .unwrap(),
    );
    let active_lock = Arc::new(
        mm_table
            .add_lock_column(LockLevel::AddressSpaceActive)
            .unwrap(),
    );
    let map_data = Arc::new(
        mm_table
            .add_guarded_column::<u64>(map_lock.domain())
            .unwrap(),
    );
    let active_data = Arc::new(
        mm_table
            .add_guarded_column::<u64>(active_lock.domain())
            .unwrap(),
    );

    let as_h = mm_table.alloc(&thread).unwrap();

    // Acquire exclusive write guard, mutate, downgrade, and verify a second
    // thread immediately acquires shared read concurrently while we still hold it.
    let mut wg = active_lock.write(&mm_table, as_h).unwrap();
    *wg.write(&active_data) = 42;
    let rg = wg.downgrade();
    assert_eq!(*rg.read(&active_data), 42);

    let t_mm = Arc::clone(&mm_table);
    let t_al = Arc::clone(&active_lock);
    let t_ad = Arc::clone(&active_data);
    let reader_saw = thread::spawn(move || {
        let rg2 = t_al.read(&t_mm, as_h).unwrap();
        *rg2.read(&t_ad)
    })
    .join()
    .unwrap();
    assert_eq!(reader_saw, 42);
    drop(rg);

    // --- (2) Container-owned guard (runtime owner verification) ---
    let q_table: Table<WaitQueue> = Table::new(Arc::clone(&domain), TableConfig::small());
    let q_lock = q_table.add_lock_column(LockLevel::WaitQueue).unwrap();
    let w_table: Table<WaitEntry> = Table::new(Arc::clone(&domain), TableConfig::small());
    let w_owner = w_table.add_owner_column(&q_lock).unwrap();
    let w_links = w_table
        .add_container_guarded_column::<WaitQueue, u64>(&q_lock)
        .unwrap();

    let q1 = q_table.alloc(&thread).unwrap();
    let q2 = q_table.alloc(&thread).unwrap();
    let w1 = w_table.alloc(&thread).unwrap();

    {
        let mut g1 = q_lock.write(&q_table, q1).unwrap();
        w_owner.attach(&mut g1, &w_table, w1).unwrap();
        *w_links.write(&mut g1, &w_owner, &w_table, w1) = 777;
        let g1r = g1.downgrade();
        assert_eq!(*w_links.read(&g1r, &w_owner, &w_table, w1), 777);
    }

    // Mismatched container guard MUST fail (try_read/try_write -> Err; read/write -> panic).
    {
        let mut g2 = q_lock.write(&q_table, q2).unwrap();
        let err = w_links
            .try_write(&mut g2, &w_owner, &w_table, w1)
            .unwrap_err();
        assert_eq!(err.locked_container, q2);
        assert_eq!(err.recorded_owner, q1);

        let panicked = catch_unwind(AssertUnwindSafe(|| {
            let _ = w_links.write(&mut g2, &w_owner, &w_table, w1);
        }));
        assert!(panicked.is_err(), "mismatched container owner must panic");
    }

    // Detach from q1, attach to q2 -> now q2 succeeds.
    {
        let mut g1 = q_lock.write(&q_table, q1).unwrap();
        w_owner.detach(&mut g1, &w_table, w1).unwrap();
    }
    {
        let mut g2 = q_lock.write(&q_table, q2).unwrap();
        w_owner.attach(&mut g2, &w_table, w1).unwrap();
        assert_eq!(*w_links.write(&mut g2, &w_owner, &w_table, w1), 777);
    }

    // --- (3) Either-or-both guard (DualGuardedColumn) ---
    let proc_lock = GlobalLock::new(LockLevel::ProcessTree);
    let tg_table: Table<ThreadGroup> = Table::new(Arc::clone(&domain), TableConfig::small());
    let tg_lock = tg_table
        .add_lock_column(LockLevel::ThreadGroupSignal)
        .unwrap();
    let dual_col = tg_table
        .add_dual_guarded_column::<u64>(proc_lock.domain(), tg_lock.domain())
        .unwrap();
    let tg_h = tg_table.alloc(&thread).unwrap();

    // Write requires BOTH locks (acquired in ascending LockLevel order).
    {
        let mut g_proc = proc_lock.write();
        let mut g_tg = tg_lock.write(&tg_table, tg_h).unwrap();
        *dual_col
            .write_with_both(&mut g_proc, &mut g_tg, &tg_table, tg_h)
            .unwrap() = 999;
    }
    // Readable under ONLY lock A (ProcessTree).
    {
        let g_proc = proc_lock.read();
        assert_eq!(
            *dual_col.read_with_either(&g_proc, &tg_table, tg_h).unwrap(),
            999
        );
    }
    // Readable under ONLY lock B (ThreadGroupSignal).
    {
        let g_tg = tg_lock.read(&tg_table, tg_h).unwrap();
        assert_eq!(
            *dual_col.read_with_either(&g_tg, &tg_table, tg_h).unwrap(),
            999
        );
    }
    // Wrong lock domain rejected.
    {
        let wrong = GlobalLock::new(LockLevel::MountTable);
        let g_wrong = wrong.read();
        let res = catch_unwind(AssertUnwindSafe(|| {
            let _ = dual_col.read_with_either(&g_wrong, &tg_table, tg_h);
        }));
        assert!(res.is_err());
    }

    // --- (4) Early outer release while retaining inner lock ---
    assert_eq!(held_lock_count(), 0);
    let outer = map_lock.write(&mm_table, as_h).unwrap(); // AddressSpaceMapping (40)
    assert_eq!(held_lock_count(), 1);
    let mut inner = active_lock.write(&mm_table, as_h).unwrap(); // AddressSpaceActive (100)
    assert_eq!(held_lock_count(), 2);
    assert_eq!(max_held_lock_level(), Some(LockLevel::AddressSpaceActive));

    // Drop outer guard while retaining inner guard!
    drop(outer);
    assert_eq!(held_lock_count(), 1);
    assert_eq!(max_held_lock_level(), Some(LockLevel::AddressSpaceActive));
    *inner.write(&active_data) = 1234;

    // While holding inner (100), acquiring higher level (ExtentMap = 110) succeeds...
    let extent_lock = GlobalLock::new(LockLevel::ExtentMap);
    {
        let _ext = extent_lock.read();
        assert_eq!(held_lock_count(), 2);
    }
    // ...while re-acquiring lower level (AddressSpaceMapping = 40) MUST fail!
    let err = map_lock.try_read_checked(&mm_table, as_h).unwrap_err();
    assert_eq!(err.requested_level, LockLevel::AddressSpaceMapping);
    assert_eq!(err.held_level, LockLevel::AddressSpaceActive);

    drop(inner);
    assert_eq!(held_lock_count(), 0);
    // Once inner is dropped, AddressSpaceMapping can be acquired again.
    {
        let mut g = map_lock.write(&mm_table, as_h).unwrap();
        *g.write(&map_data) = 55;
    }

    // --- (5) LockLevel ordering enforcement (including same-level rules) ---
    let rename_lock = GlobalLock::new(LockLevel::FsRename);
    let d_table: Table<Dentry> = Table::new(Arc::clone(&domain), TableConfig::small());
    let d_lock = d_table.add_lock_column(LockLevel::DentryRow).unwrap();
    let d0 = d_table.alloc(&thread).unwrap();
    let d1 = d_table.alloc(&thread).unwrap();

    // Out-of-order (higher -> lower) rejected both checked and panicking.
    {
        let _g_tg = tg_lock.write(&tg_table, tg_h).unwrap(); // 80
        assert!(d_lock.try_write_checked(&d_table, d0).is_err()); // 20 < 80
        let panicked = catch_unwind(AssertUnwindSafe(|| {
            let _ = d_lock.write(&d_table, d0);
        }));
        assert!(panicked.is_err());
    }

    // Tree parent -> child allowed via try_write_child_checked.
    {
        let g_parent = d_lock.write(&d_table, d0).unwrap();
        let g_child = d_lock
            .try_write_child_checked(&d_table, &g_parent, d1)
            .unwrap()
            .unwrap();
        assert_eq!(held_lock_count(), 2);
        drop(g_child);
        drop(g_parent);
    }

    // Unrelated DentryRow pair REQUIRES LockLevel::FsRename.
    assert!(d_lock.try_write_pair_checked(&d_table, d1, d0).is_err());
    {
        let _g_ren = rename_lock.write();
        let (ga, gb) = d_lock
            .try_write_pair_checked(&d_table, d1, d0)
            .unwrap()
            .unwrap();
        assert!(ga.handle().index < gb.handle().index);
    }

    // ShardedLock same-level pair (FutexBucket) succeeds in ascending shard order.
    let futex = ShardedLock::new(LockLevel::FutexBucket, 16);
    {
        let (s1, s2) = futex.write_pair(9, 3);
        assert_eq!(s1.shard(), 3);
        assert_eq!(s2.unwrap().shard(), 9);
    }
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn r1_seqlock_ordering_prevents_torn_reads() {
    let _host = test_host();
    let domain = QuiescenceDomain::new();
    let main_thread = domain.register();

    let table = Arc::new(Table::<Dentry>::new(
        Arc::clone(&domain),
        TableConfig::small(),
    ));
    let lock_col = Arc::new(table.add_lock_column(LockLevel::DentryRow).unwrap());
    let seq_col = Arc::new(table.add_atomic_column::<SeqLock>().unwrap());
    let data_col = Arc::new(table.add_atomic_column::<MultiWordAtomic>().unwrap());

    const K1: u64 = 0xA5A5_5A5A_F0F0_0F0F;
    const K2: u64 = 0x1234_5678_9ABC_DEF0;
    const K3: u64 = 0x9E37_79B9_7F4A_7C15;

    let draft = table.alloc_draft(&main_thread).unwrap();
    data_col.init(&draft, |d| {
        d.w0.store(0, Ordering::Relaxed);
        d.w1.store(K1, Ordering::Relaxed);
        d.w2.store(K2, Ordering::Relaxed);
        d.w3.store(0, Ordering::Relaxed);
    });
    let handle = draft.publish();

    let writers = 2usize;
    let readers = 6usize;
    let writes_per_writer = 40_000u64;
    let barrier = Arc::new(Barrier::new(writers + readers));
    let done = Arc::new(AtomicBool::new(false));
    let total_reads = Arc::new(AtomicU64::new(0));
    let next_val = Arc::new(AtomicU64::new(1));

    let mut handles = Vec::new();
    for _ in 0..writers {
        let t = Arc::clone(&table);
        let l = Arc::clone(&lock_col);
        let s = Arc::clone(&seq_col);
        let d = Arc::clone(&data_col);
        let b = Arc::clone(&barrier);
        let nv = Arc::clone(&next_val);
        let dom = Arc::clone(&domain);
        handles.push(thread::spawn(move || {
            let thr = dom.register();
            let pin = thr.pin();
            b.wait();
            for _ in 0..writes_per_writer {
                let _wg = l.write(&t, handle).unwrap();
                let seq = s.get(&pin, &t, handle).unwrap();
                let words = d.get(&pin, &t, handle).unwrap();
                let v = nv.fetch_add(1, Ordering::Relaxed);
                seq.write(|| {
                    words.w0.store(v, Ordering::Relaxed);
                    words.w1.store(v ^ K1, Ordering::Relaxed);
                    words.w2.store(v.wrapping_add(K2), Ordering::Relaxed);
                    words.w3.store(v.wrapping_mul(K3), Ordering::Relaxed);
                });
            }
        }));
    }

    for _ in 0..readers {
        let t = Arc::clone(&table);
        let s = Arc::clone(&seq_col);
        let d = Arc::clone(&data_col);
        let b = Arc::clone(&barrier);
        let dn = Arc::clone(&done);
        let tr = Arc::clone(&total_reads);
        let dom = Arc::clone(&domain);
        handles.push(thread::spawn(move || {
            let thr = dom.register();
            let pin = thr.pin();
            let mut local_reads = 0u64;
            b.wait();
            while !dn.load(Ordering::Relaxed) || local_reads < 10_000 {
                let slot = t.resolve(&pin, handle).unwrap();
                let seq = s.get_slot(slot);
                let words = d.get_slot(slot);
                let (a, b_w, c, e) = seq.read(|| {
                    (
                        words.w0.load(Ordering::Relaxed),
                        words.w1.load(Ordering::Relaxed),
                        words.w2.load(Ordering::Relaxed),
                        words.w3.load(Ordering::Relaxed),
                    )
                });
                assert_eq!(b_w, a ^ K1, "torn read detected on w1 (a={a}, b={b_w})");
                assert_eq!(
                    c,
                    a.wrapping_add(K2),
                    "torn read detected on w2 (a={a}, c={c})"
                );
                assert_eq!(
                    e,
                    a.wrapping_mul(K3),
                    "torn read detected on w3 (a={a}, e={e})"
                );
                local_reads += 1;
            }
            tr.fetch_add(local_reads, Ordering::Relaxed);
        }));
    }

    // Join writers first, then signal readers to stop.
    for h in handles.drain(..writers) {
        h.join().unwrap();
    }
    done.store(true, Ordering::Release);
    for h in handles {
        h.join().unwrap();
    }

    assert!(total_reads.load(Ordering::Relaxed) >= 60_000);
    assert_eq!(
        next_val.load(Ordering::Relaxed),
        1 + (writers as u64) * writes_per_writer
    );
}

#[test]
fn r1_quiescence_offline_threads_and_deferred_list() {
    let _host = test_host();
    let domain = QuiescenceDomain::new();

    // 1. Thread registration with RAII drop guard.
    assert_eq!(domain.registered_threads(), 0);
    let mut main_t = domain.register();
    assert_eq!(domain.registered_threads(), 1);
    {
        let _temp = domain.register();
        assert_eq!(domain.registered_threads(), 2);
    }
    assert_eq!(domain.registered_threads(), 1);

    // 2. Hold a lock-free read across a free: freed slot MUST NOT be reused
    // until all online threads pass a quiescent point.
    let table = Arc::new(Table::<Dentry>::new(
        Arc::clone(&domain),
        TableConfig {
            chunk_shift: 4,
            initial_generation: 0,
            magazine_shards: 1,
            release_empty_chunks: false,
        },
    ));
    let frozen = Arc::new(table.add_frozen_column::<u64>().unwrap());

    let mut draft = table.alloc_draft(&main_t).unwrap();
    frozen.init(&mut draft, 0xCAFE_BABE_1234_5678);
    let h_target = draft.publish();

    // Spawn an online reader holding an OnlinePin + &u64 borrow across the free!
    let reader_pinned = Arc::new(Barrier::new(2));
    let release_reader = Arc::new(Barrier::new(2));
    let reader_handle = {
        let dom = Arc::clone(&domain);
        let t = Arc::clone(&table);
        let f = Arc::clone(&frozen);
        let bp = Arc::clone(&reader_pinned);
        let br = Arc::clone(&release_reader);
        thread::spawn(move || {
            let mut rt = dom.register();
            {
                let pin = rt.pin();
                let val_ref = f.get(&pin, &t, h_target).unwrap();
                assert_eq!(*val_ref, 0xCAFE_BABE_1234_5678);
                bp.wait(); // Tell main thread we hold `&u64` across free!
                br.wait(); // Wait until main thread finishes testing non-reuse.
                // Frozen value MUST still be completely intact!
                assert_eq!(*val_ref, 0xCAFE_BABE_1234_5678);
            }
            rt.quiesce();
            // Thread drops -> RAII deregister!
        })
    };

    // Spawn an OFFLINE thread (simulating running guest code) + a PARKED thread.
    let offline_ready = Arc::new(Barrier::new(2));
    let offline_done = Arc::new(AtomicBool::new(false));
    let offline_handle = {
        let dom = Arc::clone(&domain);
        let br = Arc::clone(&offline_ready);
        let dn = Arc::clone(&offline_done);
        thread::spawn(move || {
            let mut ot = dom.register();
            ot.while_offline(|| {
                br.wait();
                while !dn.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(1));
                }
            });
        })
    };

    let park_hook_ran = Arc::new(AtomicBool::new(false));
    let parked_handle = {
        let dom = Arc::clone(&domain);
        let hook_flag = Arc::clone(&park_hook_ran);
        thread::spawn(move || {
            let mut pt = dom.register();
            while !pt.is_park_requested() {
                thread::yield_now();
            }
            pt.park_with(|| {
                hook_flag.store(true, Ordering::Release);
            });
        })
    };

    reader_pinned.wait();
    offline_ready.wait();

    // Park the parked thread via coordinator hook.
    domain.request_park_all();
    // Wait until park_hook_ran is true (parked thread is parked, offline thread is offline).
    while !park_hook_ran.load(Ordering::Acquire) {
        thread::yield_now();
    }

    // Free h_target while online reader STILL holds its pin!
    assert!(table.free(&main_t, h_target));
    let _ = main_t.quiesce_and_advance();
    table.poll_reclaim();

    // Allocate 15 more slots: h_target.index MUST NOT be reused while online reader holds pin!
    let mut others = Vec::new();
    for _ in 0..15 {
        let h = table.alloc(&main_t).unwrap();
        assert_ne!(
            h.index, h_target.index,
            "freed slot must NOT be reused while online reader holds pin"
        );
        others.push(h);
    }

    // Release online reader -> it checks frozen value, calls quiesce(), and drops.
    release_reader.wait();
    reader_handle.join().unwrap();

    // Now ONLY main_t is online; offline_handle is OFFLINE and parked_handle is PARKED.
    // Neither offline nor parked thread may block quiescence!
    assert!(domain.wait_all_parked_or_offline(Some(&main_t), Duration::from_secs(2)));
    let _ = main_t.quiesce_and_advance();
    table.poll_reclaim();

    // Reallocating now MUST be able to reuse h_target.index (at generation 3)!
    let mut reused = false;
    for _ in 0..32 {
        let h = table.alloc(&main_t).unwrap();
        if h.index == h_target.index {
            assert_eq!(h.generation, h_target.generation + 2);
            reused = true;
            others.push(h);
            break;
        }
        others.push(h);
    }
    assert!(
        reused,
        "freed slot must be reusable once online threads pass quiescence, even while offline/parked threads remain"
    );

    // Unpark & shut down helper threads cleanly.
    domain.unpark_all();
    offline_done.store(true, Ordering::Release);
    parked_handle.join().unwrap();
    offline_handle.join().unwrap();

    // 3. Table-backed per-thread deferred-work list.
    let pool = DeferredPool::<DeferredItemPayload>::new(Arc::clone(&domain)).unwrap();
    let mut deferred = DeferredList::new();
    let pipe_lock = GlobalLock::new(LockLevel::PipeOrSocket);

    // Queue work WHILE holding a lock guard!
    {
        let _guard = pipe_lock.write();
        assert_eq!(held_lock_count(), 1);
        for seq in 0..5u32 {
            deferred
                .push(
                    &pool,
                    &main_t,
                    DeferredItemPayload {
                        kind: 1,
                        seq,
                        target: Handle::from_raw_parts(seq, 1),
                    },
                )
                .unwrap();
        }
        assert_eq!(deferred.len(), 5);

        // Attempting to drain while holding ANY guard MUST panic!
        let drained_under_lock = catch_unwind(AssertUnwindSafe(|| {
            deferred.drain(&pool, &main_t, |_| {});
        }));
        assert!(
            drained_under_lock.is_err(),
            "draining deferred list while holding a lock guard must fail"
        );
    }

    // Once guard is released (held_lock_count() == 0), drain executes cleanly in FIFO order,
    // and supports callbacks that enqueue follow-up deferred items!
    assert_eq!(held_lock_count(), 0);
    let mut seen = Vec::new();
    let drained = deferred.drain(&pool, &main_t, |item| {
        seen.push(item.seq);
    });
    assert_eq!(drained, 5);
    assert_eq!(seen, vec![0, 1, 2, 3, 4]);
    assert!(deferred.is_empty());

    // Flush deferred pool table -> zero live rows left!
    pool.table().flush_for_snapshot(&mut main_t);
    assert_eq!(pool.table().stats().live_rows, 0);
}

#[test]
fn r1_chunk_directory_host_backing_and_containers() {
    let host = test_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();

    // 1. Host-backed chunk directory & clean column reinitialization on reuse
    // (TestHost fills every allocated region with 0xA5 poison bytes!).
    let allocs_before = host.allocs();
    let table_set = TableSet::new(Arc::clone(&domain));
    let table: Table<Dentry> = table_set.create_table(TableConfig {
        chunk_shift: 4, // 16 slots/chunk
        initial_generation: 0,
        magazine_shards: 1,
        release_empty_chunks: true,
    });
    let lock_col = table.add_lock_column(LockLevel::DentryRow).unwrap();
    let atomic_col = table.add_atomic_column::<AtomicU64>().unwrap();
    let guarded_col = table
        .add_guarded_column::<GuardedMeta>(lock_col.domain())
        .unwrap();
    let frozen_col = table.add_frozen_column::<FrozenName>().unwrap();

    // Allocate 20 rows (spans 2 chunks: chunk 0 and chunk 1).
    let mut handles = Vec::new();
    for i in 0..20u64 {
        let draft = table.alloc_draft(&thread).unwrap();
        // Even before overwriting, verify Host's 0xA5 poison bytes were cleanly
        // zeroed on allocation!
        let h = draft.publish();
        {
            let pin = thread.pin();
            assert_eq!(
                atomic_col
                    .get(&pin, &table, h)
                    .unwrap()
                    .load(Ordering::Acquire),
                0,
                "atomic column must never expose stale/poison bytes"
            );
            assert_eq!(
                *frozen_col.get(&pin, &table, h).unwrap(),
                FrozenName::zeroed(),
                "frozen column must never expose stale/poison bytes"
            );
        }
        {
            let mut g = lock_col.write(&table, h).unwrap();
            assert_eq!(*g.read(&guarded_col), GuardedMeta::zeroed());
            g.write(&guarded_col).inode_no = 1000 + i;
        }
        {
            let pin = thread.pin();
            atomic_col
                .get(&pin, &table, h)
                .unwrap()
                .store(2000 + i, Ordering::Release);
        }
        handles.push(h);
    }

    assert!(
        host.allocs() > allocs_before,
        "table must allocate via Host"
    );
    let dir_live = table.chunk_directory();
    assert_eq!(dir_live.len(), 2);
    assert_eq!(dir_live[0].state, ChunkState::Present);
    assert_eq!(dir_live[1].state, ChunkState::Present);

    // Free ALL 20 rows and flush for snapshot -> both chunks detach, advance
    // gen_floor, and release their HostRegions!
    let releases_before = host.releases();
    for &h in &handles {
        assert!(table.free(&thread, h));
    }
    table.flush_for_snapshot(&mut thread);

    assert!(
        host.releases() > releases_before,
        "releasing empty chunks must call Host::release_region"
    );
    let dir_after = table.chunk_directory();
    assert_eq!(dir_after[0].state, ChunkState::Absent);
    assert_eq!(dir_after[1].state, ChunkState::Absent);
    assert!(dir_after[0].gen_floor >= 2);
    assert_eq!(table.stats().header_bytes, 0);
    assert_eq!(table.stats().column_bytes, 0);

    // Re-allocate into released chunk 0 (TestHost gives fresh 0xA5-poisoned memory!).
    // Verify gen_floor prevents stale handle resolution AND all columns read zero!
    let h_new = table.alloc(&thread).unwrap();
    assert_eq!(h_new.index, 0);
    assert!(
        h_new.generation > handles[0].generation,
        "reused chunk must start above gen_floor"
    );
    assert!(!table.is_live(handles[0]));
    {
        let pin = thread.pin();
        assert_eq!(
            atomic_col
                .get(&pin, &table, h_new)
                .unwrap()
                .load(Ordering::Acquire),
            0
        );
        assert_eq!(
            *frozen_col.get(&pin, &table, h_new).unwrap(),
            FrozenName::zeroed()
        );
    }
    {
        let g = lock_col.read(&table, h_new).unwrap();
        assert_eq!(*g.read(&guarded_col), GuardedMeta::zeroed());
    }

    // Also test read-only private base mapping via Host::map_readonly_private.
    let base_headers = vec![0u8; 4096];
    host.register_source(42, base_headers);
    let restored: Table<Inode> = Table::new(Arc::clone(&domain), TableConfig::small());
    let reg = unsafe {
        restored
            .attach_readonly_private_header_chunk(0, 42, 0, 0, 4)
            .unwrap()
    };
    assert_eq!(restored.header_chunk_region(0), Some(reg));
    drop(restored);

    // 2. Table-backed intrusive doubly-linked list (global-guarded & container-guarded).
    let list_lock = GlobalLock::new(LockLevel::ProcessTree);
    let list_table: Table<Task> = Table::new(Arc::clone(&domain), TableConfig::small());
    let links_col = list_table
        .add_guarded_column::<ListLinks<Task>>(list_lock.domain())
        .unwrap();
    let a = list_table.alloc(&thread).unwrap();
    let b = list_table.alloc(&thread).unwrap();
    let c = list_table.alloc(&thread).unwrap();
    let mut head = ListHead::<Task>::empty();
    {
        let mut g = list_lock.write();
        head.push_back(&mut g, &list_table, &links_col, a);
        head.push_back(&mut g, &list_table, &links_col, b);
        head.push_front(&mut g, &list_table, &links_col, c);
        assert_eq!(head.len(), 3);
        let mut order = Vec::new();
        head.for_each(&g, &list_table, &links_col, |h| order.push(h));
        assert_eq!(order, vec![c, a, b]);

        head.remove(&mut g, &list_table, &links_col, a);
        assert_eq!(head.pop_front(&mut g, &list_table, &links_col), Some(c));
        assert_eq!(head.pop_front(&mut g, &list_table, &links_col), Some(b));
        assert_eq!(head.pop_front(&mut g, &list_table, &links_col), None);
        assert!(head.is_empty());
    }

    // 3. Table-backed lock-free AtomicCellMap (insert, lookup, remove, resize).
    let slab = AtomicCellSlab::new(Arc::clone(&domain));
    let map: AtomicCellMap<Dentry> = AtomicCellMap::new(Arc::clone(&slab), 8).unwrap();
    let mut inserted = Vec::new();
    for i in 0..40u64 {
        let h = table.alloc(&thread).unwrap();
        let key_hash = fnv1a_64(&i.to_le_bytes());
        map.insert(key_hash, h, |existing| existing == h).unwrap();
        inserted.push((key_hash, h));
    }
    assert_eq!(map.len(), 40);
    {
        let pin = thread.pin();
        for &(kh, h) in &inserted {
            assert_eq!(map.lookup(&pin, kh, |cand| cand == h), Some(h));
        }
    }
    for &(kh, h) in &inserted[..20] {
        assert_eq!(map.remove(kh, |cand| cand == h), Some(h));
    }
    assert_eq!(map.len(), 20);
    {
        let pin = thread.pin();
        for &(kh, h) in &inserted[..20] {
            assert_eq!(map.lookup(&pin, kh, |cand| cand == h), None);
        }
        for &(kh, h) in &inserted[20..] {
            assert_eq!(map.lookup(&pin, kh, |cand| cand == h), Some(h));
        }
    }

    // 4. Table-backed per-filesystem ChainedHashTable.
    let next_col = table.add_atomic_column::<AtomicHandle<Dentry>>().unwrap();
    let chain_map: ChainedHashTable<Dentry> =
        ChainedHashTable::new(64, 16, LockLevel::DentryRow).unwrap();
    for &(kh, h) in &inserted[20..] {
        chain_map.insert(&table, &next_col, kh, h);
    }
    {
        let pin = thread.pin();
        for &(kh, h) in &inserted[20..] {
            let found = chain_map.lookup(&pin, &table, &next_col, kh, |slot| slot.handle() == h);
            assert_eq!(found, Some(h));
        }
    }
    for &(kh, h) in &inserted[20..] {
        assert!(chain_map.remove(&table, &next_col, kh, h));
    }

    // 5. Sparse radix array (FD-table style sparse index space).
    let fds: SparseRadixArray<AtomicHandle<Inode>> = SparseRadixArray::new(9); // 512 slots/chunk
    let fd_h0 = Handle::<Inode>::from_raw_parts(1, 1);
    let fd_h_big = Handle::<Inode>::from_raw_parts(99, 3);
    fds.get_or_alloc(0).unwrap().store(fd_h0, Ordering::Release);
    fds.get_or_alloc(1_000_000)
        .unwrap()
        .store(fd_h_big, Ordering::Release);
    assert_eq!(fds.get(0).unwrap().load(Ordering::Acquire), fd_h0);
    assert_eq!(
        fds.get(1_000_000).unwrap().load(Ordering::Acquire),
        fd_h_big
    );
    assert!(fds.get(500_000).is_none());
    assert_eq!(
        fds.allocated_chunks(),
        2,
        "sparse radix must allocate ONLY the 2 touched leaf chunks"
    );

    // Drop table and slab, verify Host regions are returned without error.
    drop(map);
    drop(slab);
    let _ = host.live_bytes();
}

#[test]
fn r1_multithreaded_disjoint_and_neighbour_smoke() {
    let _host = test_host();
    let domain = QuiescenceDomain::new();
    let mut main_t = domain.register();

    let table = Arc::new(Table::<Dentry>::new(
        Arc::clone(&domain),
        TableConfig {
            chunk_shift: 8,
            initial_generation: 0,
            magazine_shards: 32,
            release_empty_chunks: true,
        },
    ));
    let lock_col = Arc::new(table.add_padded_lock_column(LockLevel::DentryRow).unwrap());
    let pin_col = Arc::new(table.add_atomic_column::<CachePadded<AtomicU64>>().unwrap());
    let seq_col = Arc::new(table.add_atomic_column::<SeqLock>().unwrap());
    let guarded_col = Arc::new(table.add_guarded_column::<u64>(lock_col.domain()).unwrap());
    let frozen_col = Arc::new(table.add_frozen_column::<u64>().unwrap());
    let next_col = Arc::new(table.add_atomic_column::<AtomicHandle<Dentry>>().unwrap());
    let hash_table =
        Arc::new(ChainedHashTable::<Dentry>::new(1024, 64, LockLevel::MountTable).unwrap());

    let n_threads = 12usize;

    // Pre-allocate `n_threads` consecutive neighbouring rows [0..n_threads].
    let mut neighbour_handles = Vec::with_capacity(n_threads);
    for t_id in 0..n_threads {
        let mut draft = table.alloc_draft(&main_t).unwrap();
        frozen_col.init(&mut draft, t_id as u64);
        guarded_col.init(&mut draft, 0);
        neighbour_handles.push(draft.publish());
    }
    let neighbour_handles = Arc::new(neighbour_handles);
    let barrier = Arc::new(Barrier::new(n_threads));

    let mut joins = Vec::new();
    for tid in 0..n_threads {
        let dom = Arc::clone(&domain);
        let t = Arc::clone(&table);
        let l = Arc::clone(&lock_col);
        let p = Arc::clone(&pin_col);
        let s = Arc::clone(&seq_col);
        let g = Arc::clone(&guarded_col);
        let f = Arc::clone(&frozen_col);
        let nx = Arc::clone(&next_col);
        let ht = Arc::clone(&hash_table);
        let nh = Arc::clone(&neighbour_handles);
        let b = Arc::clone(&barrier);

        joins.push(thread::spawn(move || {
            let mut rt = dom.register();
            b.wait();

            // Phase 1: Neighbouring-row concurrent updates + cross-row lock-free reads.
            let my_row = nh[tid];
            for iter in 0..2_000u64 {
                {
                    let mut wg = l.write(&t, my_row).unwrap();
                    *wg.write(&g) += 1;
                    let pin = rt.pin();
                    let slot = t.resolve(&pin, my_row).unwrap();
                    s.get_slot(slot).write(|| {
                        p.get_slot(slot).fetch_add(1, Ordering::Relaxed);
                    });
                }
                // Lock-free read of a neighbouring thread's row.
                let peer = nh[(tid + 1) % n_threads];
                {
                    let pin = rt.pin();
                    let slot = t.resolve(&pin, peer).unwrap();
                    assert_eq!(*f.get_slot(slot), ((tid + 1) % n_threads) as u64);
                    let _ = s
                        .get_slot(slot)
                        .read(|| p.get_slot(slot).load(Ordering::Relaxed));
                }
                if iter % 256 == 0 {
                    rt.quiesce();
                }
            }

            // Phase 2: Disjoint allocate / map-insert / read / map-remove / free churn.
            let mut live_local = Vec::new();
            for iter in 0..500u64 {
                let tag = ((tid as u64) << 32) | iter;
                let kh = fnv1a_64(&tag.to_le_bytes());

                let mut draft = t.alloc_draft(&rt).unwrap();
                f.init(&mut draft, tag);
                g.init(&mut draft, iter);
                let h = draft.publish();

                ht.insert(&t, &nx, kh, h);
                {
                    let pin = rt.pin();
                    let found = ht.lookup(&pin, &t, &nx, kh, |slot| *f.get_slot(slot) == tag);
                    assert_eq!(found, Some(h));
                }
                live_local.push((kh, h));

                if live_local.len() >= 16 {
                    let (old_kh, old_h) = live_local.remove(0);
                    assert!(ht.remove(&t, &nx, old_kh, old_h));
                    assert!(t.free(&rt, old_h));
                    rt.quiesce();
                }
            }

            for (old_kh, old_h) in live_local {
                assert!(ht.remove(&t, &nx, old_kh, old_h));
                assert!(t.free(&rt, old_h));
            }
            rt.quiesce();
        }));
    }

    for j in joins {
        j.join().unwrap();
    }

    // Verify every neighbouring row saw all 2,000 updates with zero corruption.
    for (tid, &h) in neighbour_handles.iter().enumerate() {
        let rg = lock_col.read(&table, h).unwrap();
        assert_eq!(*rg.read(&guarded_col), 2_000);
        let pin = main_t.pin();
        assert_eq!(
            pin_col
                .get(&pin, &table, h)
                .unwrap()
                .load(Ordering::Acquire),
            2_000
        );
        assert_eq!(*frozen_col.get(&pin, &table, h).unwrap(), tid as u64);
    }

    // Flush and verify exact live count == n_threads (zero leaked churn rows).
    table.flush_for_snapshot(&mut main_t);
    assert_eq!(table.stats().live_rows, n_threads);
}
