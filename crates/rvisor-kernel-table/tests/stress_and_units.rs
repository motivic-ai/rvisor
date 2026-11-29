//! Additional unit and multithreaded stress tests for `rvisor-kernel-table`.

use core::alloc::Layout;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Barrier, Mutex, OnceLock};
use std::thread;
use std::time::Instant;

use rvisor_kernel_core::kind::{Dentry, Task, WaitEntry, WaitQueue};
use rvisor_kernel_core::{Host, HostError, HostRegion, LockLevel, RegionId, init_host};
use rvisor_kernel_table::{
    AtomicCellMap, AtomicCellSlab, AtomicHandle, ChainedHashTable, ListHead, ListLinks,
    QuiescenceDomain, SparseRadixArray, Table, TableConfig, TableSet,
};

struct UnitHost {
    next_id: AtomicU64,
    regions: Mutex<HashMap<RegionId, (*mut u8, Layout)>>,
    start: Instant,
}

// SAFETY: Regions allocated via `std::alloc::alloc` are owned by `UnitHost`.
unsafe impl Send for UnitHost {}
unsafe impl Sync for UnitHost {}

impl Host for UnitHost {
    fn page_size(&self) -> usize {
        4096
    }

    fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
        let aligned = len.max(4096).div_ceil(4096) * 4096;
        let layout = Layout::from_size_align(aligned, 4096).unwrap();
        // SAFETY: Valid non-zero page-aligned layout.
        let ptr = unsafe { std::alloc::alloc_zeroed(layout) };
        if ptr.is_null() {
            return Err(HostError::OutOfMemory);
        }
        let id = RegionId(self.next_id.fetch_add(1, Ordering::Relaxed));
        self.regions.lock().unwrap().insert(id, (ptr, layout));
        Ok(HostRegion {
            id,
            base: ptr as usize,
            len: aligned,
        })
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
        // SAFETY: Matching allocation from `alloc_region`.
        unsafe {
            std::alloc::dealloc(ptr, layout);
        }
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

    fn write_console(&self, _: &[u8]) {}
}

fn ensure_host() {
    static INIT: OnceLock<()> = OnceLock::new();
    INIT.get_or_init(|| {
        let h: &'static UnitHost = Box::leak(Box::new(UnitHost {
            next_id: AtomicU64::new(1),
            regions: Mutex::new(HashMap::new()),
            start: Instant::now(),
        }));
        let _ = init_host(h);
    });
}

#[test]
fn draft_slot_drop_aborts_cleanly_without_leaking_or_bumping_gen() {
    ensure_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();
    let table: Table<Task> = Table::new(Arc::clone(&domain), TableConfig::small());

    {
        let draft = table.alloc_draft(&thread).unwrap();
        let preview = draft.preview_handle();
        assert_eq!(preview.index, 0);
        assert_eq!(preview.generation, 1);
        // Drop without publish!
    }

    assert_eq!(table.generation_of(0), Some(0));
    assert_eq!(table.stats().live_rows, 0);

    let h = table.alloc(&thread).unwrap();
    assert_eq!(h.index, 0);
    assert_eq!(h.generation, 1);
    assert_eq!(table.stats().live_rows, 1);

    assert!(table.free(&thread, h));
    table.flush_for_snapshot(&mut thread);
    assert_eq!(table.stats().live_rows, 0);
}

#[test]
fn container_guarded_intrusive_list_attach_detach_roundtrip() {
    ensure_host();
    let domain = QuiescenceDomain::new();
    let thread = domain.register();

    let set = TableSet::new(Arc::clone(&domain));
    let q_table: Table<WaitQueue> = set.create_table(TableConfig::small());
    let q_lock = q_table.add_lock_column(LockLevel::WaitQueue).unwrap();
    let q_head = q_table
        .add_guarded_column::<ListHead<WaitEntry>>(q_lock.domain())
        .unwrap();

    let w_table: Table<WaitEntry> = set.create_table(TableConfig::small());
    let w_owner = w_table.add_owner_column(&q_lock).unwrap();
    let w_links = w_table
        .add_container_guarded_column::<WaitQueue, ListLinks<WaitEntry>>(&q_lock)
        .unwrap();

    let q = q_table.alloc(&thread).unwrap();
    let e1 = w_table.alloc(&thread).unwrap();
    let e2 = w_table.alloc(&thread).unwrap();
    let e3 = w_table.alloc(&thread).unwrap();

    {
        let mut qg = q_lock.write(&q_table, q).unwrap();
        let mut head = *qg.read(&q_head);
        head.push_back_container(&mut qg, &w_owner, &w_table, &w_links, e1);
        head.push_back_container(&mut qg, &w_owner, &w_table, &w_links, e2);
        head.push_back_container(&mut qg, &w_owner, &w_table, &w_links, e3);
        assert_eq!(head.len(), 3);

        head.remove_container(&mut qg, &w_owner, &w_table, &w_links, e2);
        assert_eq!(
            w_owner.owner_of(&w_table, e2),
            Some(rvisor_kernel_table::Handle::INVALID)
        );
        assert_eq!(
            head.pop_front_container(&mut qg, &w_owner, &w_table, &w_links),
            Some(e1)
        );
        assert_eq!(
            head.pop_front_container(&mut qg, &w_owner, &w_table, &w_links),
            Some(e3)
        );
        assert!(head.is_empty());
        *qg.write(&q_head) = head;
    }
}

#[test]
fn atomic_cell_map_concurrent_readers_during_resizes_and_tombstones() {
    ensure_host();
    let domain = QuiescenceDomain::new();
    let mut main_t = domain.register();
    let table = Arc::new(Table::<Dentry>::new(
        Arc::clone(&domain),
        TableConfig::small(),
    ));
    let slab = AtomicCellSlab::new(Arc::clone(&domain));
    let map = Arc::new(AtomicCellMap::<Dentry>::new(Arc::clone(&slab), 8).unwrap());

    // Pre-insert permanent keys that must ALWAYS be found by lock-free readers
    // even while the writer triggers dozens of resizes & tombstone compactions.
    let mut pinned = Vec::new();
    for k in 1u64..=16 {
        let h = table.alloc(&main_t).unwrap();
        let kh = k.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        map.insert(kh, h, |x| x == h).unwrap();
        pinned.push((kh, h));
    }
    let pinned = Arc::new(pinned);
    let stop = Arc::new(AtomicBool::new(false));
    let barrier = Arc::new(Barrier::new(5));

    let mut readers = Vec::new();
    for _ in 0..4 {
        let dom = Arc::clone(&domain);
        let m = Arc::clone(&map);
        let p = Arc::clone(&pinned);
        let st = Arc::clone(&stop);
        let b = Arc::clone(&barrier);
        readers.push(thread::spawn(move || {
            let mut rt = dom.register();
            b.wait();
            let mut rounds = 0u64;
            while !st.load(Ordering::Acquire) || rounds < 200 {
                {
                    let pin = rt.pin();
                    for &(kh, h) in p.iter() {
                        assert_eq!(
                            m.lookup(&pin, kh, |cand| cand == h),
                            Some(h),
                            "permanent key vanished during concurrent resize!"
                        );
                    }
                }
                rt.quiesce();
                rounds += 1;
            }
        }));
    }

    barrier.wait();
    for round in 0..30u64 {
        let mut temp = Vec::new();
        for j in 0..64u64 {
            let kh = ((round + 100) << 16 | j).wrapping_mul(0x517C_C1B7_2722_0A95);
            let h = table.alloc(&main_t).unwrap();
            map.insert(kh, h, |x| x == h).unwrap();
            temp.push((kh, h));
        }
        for (kh, h) in temp {
            assert_eq!(map.remove(kh, |x| x == h), Some(h));
            assert!(table.free(&main_t, h));
        }
        main_t.quiesce();
        slab.poll_reclaim();
    }

    stop.store(true, Ordering::Release);
    for r in readers {
        r.join().unwrap();
    }
    let _ = main_t.quiesce_and_advance();
    slab.poll_reclaim();
}

#[test]
fn row_lock_heavy_contention_and_downgrade_stress() {
    ensure_host();
    let domain = QuiescenceDomain::new();
    let main_t = domain.register();
    let table = Arc::new(Table::<Dentry>::new(
        Arc::clone(&domain),
        TableConfig::small(),
    ));
    let lock_col = Arc::new(table.add_lock_column(LockLevel::DentryRow).unwrap());
    let val_col = Arc::new(table.add_guarded_column::<u64>(lock_col.domain()).unwrap());
    let h = table.alloc(&main_t).unwrap();

    let n_threads = 8usize;
    let iters = 2_000u64;
    let barrier = Arc::new(Barrier::new(n_threads));

    let mut joins = Vec::new();
    for tid in 0..n_threads {
        let t = Arc::clone(&table);
        let l = Arc::clone(&lock_col);
        let v = Arc::clone(&val_col);
        let b = Arc::clone(&barrier);
        joins.push(thread::spawn(move || {
            b.wait();
            for i in 0..iters {
                if (i + tid as u64).is_multiple_of(3) {
                    let mut wg = l.write(&t, h).unwrap();
                    let cur = *wg.read(&v);
                    *wg.write(&v) = cur + 1;
                    let rg = wg.downgrade();
                    assert!(*rg.read(&v) > cur);
                } else {
                    let rg = l.read(&t, h).unwrap();
                    let _ = *rg.read(&v);
                }
            }
        }));
    }

    for j in joins {
        j.join().unwrap();
    }

    let expected: u64 = (0..n_threads)
        .map(|tid| {
            (0..iters)
                .filter(|i| (i + tid as u64).is_multiple_of(3))
                .count() as u64
        })
        .sum();
    let rg = lock_col.read(&table, h).unwrap();
    assert_eq!(*rg.read(&val_col), expected);
}

#[test]
fn overflow_chunks_beyond_direct_array_and_sparse_radix() {
    ensure_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();

    // Force > DIRECT_CHUNKS (16) chunks by using chunk_shift = 2 (4 slots/chunk)
    // and allocating 100 rows (= 25 chunks -> exercises 2-level radix overflow!).
    let table: Table<Dentry> = Table::new(
        Arc::clone(&domain),
        TableConfig {
            chunk_shift: 2,
            initial_generation: 0,
            magazine_shards: 1,
            release_empty_chunks: true,
        },
    );
    let data = table.add_frozen_column::<u64>().unwrap();

    let mut handles = Vec::new();
    for i in 0..100u64 {
        let mut draft = table.alloc_draft(&thread).unwrap();
        data.init(&mut draft, i * 17);
        handles.push(draft.publish());
    }
    assert_eq!(table.stats().present_chunks, 25);

    {
        let pin = thread.pin();
        for (i, &h) in handles.iter().enumerate() {
            assert_eq!(*data.get(&pin, &table, h).unwrap(), (i as u64) * 17);
        }
    }

    for h in handles {
        assert!(table.free(&thread, h));
    }
    table.flush_for_snapshot(&mut thread);
    assert_eq!(table.stats().live_rows, 0);
    assert_eq!(table.stats().present_chunks, 0);

    // ChainedHashTable + SparseRadixArray sanity on high indices.
    let sparse: SparseRadixArray<AtomicHandle<Dentry>> = SparseRadixArray::new(6); // 64 slots/chunk
    let h_hi = rvisor_kernel_table::Handle::<Dentry>::from_raw_parts(77, 5);
    sparse
        .get_or_alloc(2_000_000)
        .unwrap()
        .store(h_hi, Ordering::Release);
    assert_eq!(sparse.get(2_000_000).unwrap().load(Ordering::Acquire), h_hi);
    assert_eq!(sparse.allocated_chunks(), 1);

    let chain: ChainedHashTable<Dentry> =
        ChainedHashTable::new(32, 8, LockLevel::DentryRow).unwrap();
    assert!(chain.allocated_bytes() >= 4096);
}

#[test]
fn ownership_bind_rejects_double_bind_and_allows_rebind_after_unbind() {
    ensure_host();
    let domain = QuiescenceDomain::new();
    let thread = domain.register();
    let table: Table<rvisor_kernel_core::kind::Task> = Table::new(domain, TableConfig::small());
    let ownership = table.add_ownership_column().unwrap();
    let regs = table.add_private_column::<u64>().unwrap();

    let h = table.alloc(&thread).unwrap();
    assert_eq!(
        ownership.state_of(&table, h),
        Some(rvisor_kernel_table::OwnershipState::Unbound)
    );

    let mut owner1 = ownership.bind_owner(&table, h).expect("first bind");
    *regs.get_mut(&mut owner1) = 42;
    assert_eq!(
        ownership.state_of(&table, h),
        Some(rvisor_kernel_table::OwnershipState::Running)
    );

    // Second bind on already-bound row MUST fail so safe Rust cannot alias `&mut`.
    assert!(ownership.bind_owner(&table, h).is_none());

    // Even when parked, binding a second owner MUST fail.
    let parked = owner1.park(&ownership, &table);
    assert!(ownership.bind_owner(&table, h).is_none());

    let owner1 = parked.resume(&ownership, &table);
    owner1.unbind(&ownership, &table);
    assert_eq!(
        ownership.state_of(&table, h),
        Some(rvisor_kernel_table::OwnershipState::Unbound)
    );

    // After explicit unbind, a fresh owner can be bound cleanly.
    let owner2 = ownership
        .bind_owner(&table, h)
        .expect("rebind after unbind");
    assert_eq!(*regs.get(&owner2), 42);
    owner2.unbind(&ownership, &table);
}
