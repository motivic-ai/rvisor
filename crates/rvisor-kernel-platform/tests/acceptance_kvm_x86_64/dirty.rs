use crate::harness::*;

#[test]
fn kvm_x86_64_native_dirty_tracking_two_regions() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let host = LinuxHost::new();
    let code_reg = host.alloc_backing(PAGE).expect("alloc code");
    let reg_a = host.alloc_backing(8 * PAGE).expect("alloc region A");
    let reg_b = host.alloc_backing(8 * PAGE).expect("alloc region B");

    // Code snippet 0 (+0x00): warm-up reads of code page, reg_a page 0, and reg_b page 0
    //   before opening the dirty-tracking window (in Linux KVM, cold NPT faults on a
    //   writable memfd slot eagerly create writable 4 KiB SPTEs; enabling
    //   KVM_MEM_LOG_DIRTY_PAGES write-protects existing SPTEs so subsequent reads and
    //   instruction fetches produce zero dirty bits).
    // Code snippet 1 (+0x20):
    //   Read reg_a page 0 and reg_b page 0 (must NOT mark either dirty!), then write:
    //   reg_a page 1 ([rdi + 0x1000]), reg_a page 2 ([rdi + 0x2000]),
    //   reg_a page 6 ([rdi + 0x6000]), reg_b page 4 ([rsi + 0x4000]), then syscall.
    // Code snippet 2 (+0x60):
    //   Write ONLY reg_a page 1 ([rdi + 0x1000]), then syscall (verifies re-arming).
    let snippet0: &[u8] = &[
        0x48, 0x8b, 0x07, // mov rax, [rdi]             (warm-read page 0 of A)
        0x48, 0x8b, 0x06, // mov rax, [rsi]             (warm-read page 0 of B)
        0x0f, 0x05, // syscall
    ];
    let snippet1: &[u8] = &[
        0x48, 0x8b, 0x07, // mov rax, [rdi]             (read page 0 of A)
        0x48, 0x8b, 0x06, // mov rax, [rsi]             (read page 0 of B)
        0x48, 0xc7, 0x87, 0x00, 0x10, 0x00, 0x00, 0x01, 0x00, 0x00,
        0x00, // mov qword [rdi+0x1000], 1
        0x48, 0xc7, 0x87, 0x00, 0x20, 0x00, 0x00, 0x02, 0x00, 0x00,
        0x00, // mov qword [rdi+0x2000], 2
        0x48, 0xc7, 0x87, 0x00, 0x60, 0x00, 0x00, 0x06, 0x00, 0x00,
        0x00, // mov qword [rdi+0x6000], 6
        0x48, 0xc7, 0x86, 0x00, 0x40, 0x00, 0x00, 0x04, 0x00, 0x00,
        0x00, // mov qword [rsi+0x4000], 4
        0x0f, 0x05, // syscall
    ];
    let snippet2: &[u8] = &[
        0x48, 0xc7, 0x87, 0x00, 0x10, 0x00, 0x00, 0x99, 0x00, 0x00,
        0x00, // mov qword [rdi+0x1000], 0x99
        0x0f, 0x05, // syscall
    ];
    write_bytes(code_reg.base, 0x00, snippet0);
    write_bytes(code_reg.base, 0x20, snippet1);
    write_bytes(code_reg.base, 0x60, snippet2);

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    let code_va = 0x0040_0000u64;
    let va_a = 0x0100_0000u64;
    let va_b = 0x0200_0000u64;

    kvm.map(
        space,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: code_reg.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    kvm.map(
        space,
        GuestRange::new(va_a, 8 * PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: reg_a.id,
            offset: 0,
            len: 8 * PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map reg_a");
    kvm.map(
        space,
        GuestRange::new(va_b, 8 * PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: reg_b.id,
            offset: 0,
            len: 8 * PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map reg_b");

    // Exactly 3 whole-region backing memslots (1 per RegionId, never per-page).
    assert_eq!(kvm.backing_memslot_count(), 3);

    // Disabled by default -> take_dirty returns None.
    assert_eq!(kvm.take_dirty(), None);

    // Run warm-up reads (code page + reg_a[0] + reg_b[0]) before enabling dirty tracking.
    let mut regs = X86_64::init_user_regs(code_va, va_a + 7 * PAGE_SIZE);
    regs.rdi = va_a;
    regs.rsi = va_b;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("run warmup"),
        Exit::Syscall
    );

    // Enable native KVM dirty tracking (write-protects existing NPT/EPT SPTEs).
    kvm.set_dirty_tracking(true)
        .expect("set_dirty_tracking(true)");

    // Execute snippet 1 (re-reads code page, reg_a[0], reg_b[0]; writes specific pages).
    regs.rip = code_va + 0x20;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("run snippet1"),
        Exit::Syscall
    );

    let dirty1 = kvm.take_dirty().expect("take_dirty while enabled");
    assert_eq!(
        dirty1.ranges,
        vec![
            DirtyRange {
                region: reg_a.id,
                page_offset: 1,
                page_count: 2,
            },
            DirtyRange {
                region: reg_a.id,
                page_offset: 6,
                page_count: 1,
            },
            DirtyRange {
                region: reg_b.id,
                page_offset: 4,
                page_count: 1,
            },
        ],
        "dirty ranges must match exact written pages mapped to RegionId (never GPAs)"
    );

    // Second drain with no guest writes must be empty.
    let dirty2 = kvm.take_dirty().expect("take_dirty second drain");
    assert!(
        dirty2.ranges.is_empty(),
        "expected empty dirty set on second drain, got {:?}",
        dirty2.ranges
    );

    // Execute snippet 2 (re-write page 1 of reg_a) -> confirms KVM re-armed write-protection!
    regs.rip = code_va + 0x60;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("run snippet2"),
        Exit::Syscall
    );
    let dirty3 = kvm.take_dirty().expect("take_dirty after re-write");
    assert_eq!(
        dirty3.ranges,
        vec![DirtyRange {
            region: reg_a.id,
            page_offset: 1,
            page_count: 1,
        }]
    );

    // Also verify a brand-new backing region mapped WHILE dirty tracking is enabled
    // automatically registers with KVM_MEM_LOG_DIRTY_PAGES.
    let reg_c = host.alloc_backing(4 * PAGE).expect("alloc region C");
    let va_c = 0x0300_0000u64;
    kvm.map(
        space,
        GuestRange::new(va_c, 4 * PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: reg_c.id,
            offset: 0,
            len: 4 * PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map reg_c while dirty tracking active");
    assert_eq!(kvm.backing_memslot_count(), 4);
    regs.rip = code_va + 0x60; // writes [rdi + 0x1000] (page 1)
    regs.rdi = va_c;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("run reg_c write"),
        Exit::Syscall
    );
    let dirty4 = kvm.take_dirty().expect("take_dirty for reg_c");
    assert_eq!(
        dirty4.ranges,
        vec![DirtyRange {
            region: reg_c.id,
            page_offset: 1,
            page_count: 1,
        }]
    );

    // Disable dirty tracking -> take_dirty returns None again.
    kvm.set_dirty_tracking(false)
        .expect("set_dirty_tracking(false)");
    assert_eq!(kvm.take_dirty(), None);

    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(reg_c.id).expect("release reg_c");
    host.release_region(reg_b.id).expect("release reg_b");
    host.release_region(reg_a.id).expect("release reg_a");
    host.release_region(code_reg.id).expect("release code_reg");
}

#[test]
fn kvm_x86_64_dirty_tracking_nonzero_extent_offset() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let host = LinuxHost::new();
    let code_reg = host.alloc_backing(PAGE).expect("alloc code");
    let data_reg = host.alloc_backing(16 * PAGE).expect("alloc 16-page data");

    // +0x00: warm-up read `[rdi]` -> syscall
    write_bytes(code_reg.base, 0x00, &[0x48, 0x8b, 0x07, 0x0f, 0x05]);
    // +0x10: write `[rdi]` (extent page 0 -> backing page 5),
    //        write `[rdi + 0x2000]` (extent page 2 -> backing page 7),
    //        write `[rdi + 0x3000]` (extent page 3 -> backing page 8),
    //        then syscall.
    let write_snippet: &[u8] = &[
        0x48, 0xc7, 0x07, 0x01, 0x00, 0x00, 0x00, // mov qword [rdi], 1
        0x48, 0xc7, 0x87, 0x00, 0x20, 0x00, 0x00, 0x02, 0x00, 0x00,
        0x00, // mov qword [rdi+0x2000], 2
        0x48, 0xc7, 0x87, 0x00, 0x30, 0x00, 0x00, 0x03, 0x00, 0x00,
        0x00, // mov qword [rdi+0x3000], 3
        0x0f, 0x05, // syscall
    ];
    write_bytes(code_reg.base, 0x10, write_snippet);

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let code_va = 0x0040_0000u64;
    let data_va = 0x0100_0000u64;

    kvm.map(
        space,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: code_reg.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    // Non-zero ExtentRun::offset = 5 pages into `data_reg`.
    kvm.map(
        space,
        GuestRange::new(data_va, 6 * PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: data_reg.id,
            offset: 5 * PAGE_SIZE,
            len: 6 * PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map data with nonzero extent offset");

    // Warm-up read before enabling dirty tracking.
    let mut regs = X86_64::init_user_regs(code_va, data_va + 5 * PAGE_SIZE);
    regs.rdi = data_va;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("warmup"),
        Exit::Syscall
    );

    kvm.set_dirty_tracking(true)
        .expect("set_dirty_tracking(true)");

    regs.rip = code_va + 0x10;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("run writes"),
        Exit::Syscall
    );

    let dirty = kvm.take_dirty().expect("take_dirty");
    assert_eq!(
        dirty.ranges,
        vec![
            DirtyRange {
                region: data_reg.id,
                page_offset: 5,
                page_count: 1,
            },
            DirtyRange {
                region: data_reg.id,
                page_offset: 7,
                page_count: 2,
            },
        ],
        "DirtyRange.page_offset must reflect backing-relative page indices (5, 7..9)"
    );

    kvm.set_dirty_tracking(false)
        .expect("set_dirty_tracking(false)");
    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(data_reg.id).expect("release data_reg");
    host.release_region(code_reg.id).expect("release code_reg");
}

/// Helper: build a small Ring-3 guest loop that writes `rsi` pages starting at
/// `rdi` with byte stride `rdx` (storing `cl`), then executes `syscall`.
///
/// ```asm
///   test rsi, rsi       ; 48 85 f6
///   jz done (+10)       ; 74 0a
/// loop:
///   mov [rdi], cl       ; 88 0f
///   add rdi, rdx        ; 48 01 d7
///   dec rsi             ; 48 ff ce
///   jnz loop (-10)      ; 75 f6
/// done:
///   mov eax, 39         ; b8 27 00 00 00  (SYS_getpid)
///   syscall             ; 0f 05
/// ```
const DIRTY_LOOP_CODE: [u8; 23] = [
    0x48, 0x85, 0xf6, // test rsi, rsi
    0x74, 0x0a, // jz +10
    0x88, 0x0f, // mov [rdi], cl
    0x48, 0x01, 0xd7, // add rdi, rdx
    0x48, 0xff, 0xce, // dec rsi
    0x75, 0xf6, // jnz -10
    0xb8, 0x27, 0x00, 0x00, 0x00, // mov eax, 39
    0x0f, 0x05, // syscall
    0x90, // nop
];

fn expand_dirty_ranges(ranges: &[DirtyRange], target_region: RegionId) -> Vec<u64> {
    let mut pages = Vec::new();
    for r in ranges {
        if r.region == target_region {
            for p in r.page_offset..(r.page_offset + r.page_count) {
                pages.push(p);
            }
        }
    }
    pages.sort_unstable();
    pages
}

/// 1. Fast path (`DirtyRing`) vs forced legacy fallback (`LegacyBitmap`) parity
///    on clean pass (0 dirty), single-page write, multi-page sparse writes, and
///    2 MiB huge-page write.
#[test]
fn kvm_x86_64_dirty_mode_parity_clean_sparse_and_2m_huge() {
    let Some(probe) = try_kvm() else {
        return;
    };
    let modes = if probe.dirty_mode() == KvmDirtyMode::DirtyRing {
        vec![KvmDirtyMode::DirtyRing, KvmDirtyMode::LegacyBitmap]
    } else {
        vec![KvmDirtyMode::LegacyBitmap]
    };
    drop(probe);

    for mode in modes {
        let host = LinuxHost::new();
        let kvm = KvmPlatform::with_registry_and_dirty_mode(host.registry(), mode)
            .expect("KvmPlatform with explicit dirty mode");
        assert_eq!(kvm.dirty_mode(), mode);

        let code_reg = host.alloc_backing(PAGE).expect("alloc code");
        write_bytes(code_reg.base, 0, &DIRTY_LOOP_CODE);

        // 4 MiB backing mapped as two 2 MiB `PDE_PS` huge pages.
        let data_len = 2 * HUGE_2M;
        let data_reg = host.alloc_backing(data_len).expect("alloc 4 MiB data");

        let space = kvm.new_address_space().expect("new_address_space");
        let vcpu = kvm
            .new_vcpu(&VcpuConfig {
                id: VcpuId(0),
                ..Default::default()
            })
            .expect("new_vcpu");

        let code_va = 0x0040_0000u64;
        let data_va = 0x0080_0000u64; // 2 MiB-aligned
        kvm.map(
            space,
            GuestRange::new(code_va, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: code_reg.id,
                offset: 0,
                len: PAGE_SIZE,
            }),
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
        kvm.map(
            space,
            GuestRange::new(data_va, data_len as u64),
            MapSource::Extents(ExtentRun {
                region: data_reg.id,
                offset: 0,
                len: data_len as u64,
            }),
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map 4 MiB huge data");
        let stats = kvm.page_table_stats(space).expect("page_table_stats");
        assert_eq!(stats.huge_pdes, 2, "4 MiB mapping must use two 2 MiB PDEs");

        // Warm-up writes before enabling dirty tracking.
        let mut regs = X86_64::init_user_regs(code_va, 0x0041_0000);
        regs.rdi = data_va;
        regs.rsi = 8;
        regs.rdx = 128 * PAGE_SIZE;
        regs.rcx = 0x11;
        assert_eq!(kvm.run(vcpu, space, &mut regs).unwrap(), Exit::Syscall);

        // Enable dirty tracking: immediate clean pass must return empty.
        // Warm up `code_reg` NPT entry before opening the dirty-tracking window.
        let mut warm = X86_64::init_user_regs(code_va, 0x0041_0000);
        warm.rsi = 0;
        assert_eq!(kvm.run(vcpu, space, &mut warm).unwrap(), Exit::Syscall);

        kvm.set_dirty_tracking(true)
            .expect("set_dirty_tracking(true)");
        let clean = kvm.take_dirty().expect("take_dirty clean");
        assert!(
            clean.ranges.is_empty(),
            "{mode:?}: expected empty dirty set right after enable, got {:?}",
            clean.ranges
        );

        // Single-page write inside 2 MiB huge page (page 513 = 2nd 2 MiB page, 4 KiB page #1).
        let mut regs = X86_64::init_user_regs(code_va, 0x0041_0000);
        regs.rdi = data_va + 513 * PAGE_SIZE;
        regs.rsi = 1;
        regs.rdx = PAGE_SIZE;
        regs.rcx = 0x22;
        assert_eq!(kvm.run(vcpu, space, &mut regs).unwrap(), Exit::Syscall);
        let d1 = kvm.take_dirty().expect("take_dirty single page");
        assert_eq!(
            d1.ranges,
            vec![DirtyRange {
                region: data_reg.id,
                page_offset: 513,
                page_count: 1,
            }],
            "{mode:?}: single 4 KiB write inside 2 MiB huge page must report exact 4 KiB offset"
        );

        // Clean pass after drain must be empty.
        let clean2 = kvm.take_dirty().expect("take_dirty clean2");
        assert!(clean2.ranges.is_empty(), "{mode:?}: expected empty clean2");

        // Multi-page sparse write across both 2 MiB huge pages: pages 0, 128, 256, ..., 896.
        let mut regs = X86_64::init_user_regs(code_va, 0x0041_0000);
        regs.rdi = data_va;
        regs.rsi = 8;
        regs.rdx = 128 * PAGE_SIZE;
        regs.rcx = 0x33;
        assert_eq!(kvm.run(vcpu, space, &mut regs).unwrap(), Exit::Syscall);
        let d2 = kvm.take_dirty().expect("take_dirty sparse");
        let expected_sparse: Vec<DirtyRange> = (0..8u64)
            .map(|i| DirtyRange {
                region: data_reg.id,
                page_offset: i * 128,
                page_count: 1,
            })
            .collect();
        assert_eq!(
            d2.ranges, expected_sparse,
            "{mode:?}: sparse dirty mismatch"
        );

        kvm.set_dirty_tracking(false)
            .expect("set_dirty_tracking(false)");
        kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
        kvm.destroy_address_space(space).expect("destroy space");
        host.release_region(data_reg.id).expect("release data");
        host.release_region(code_reg.id).expect("release code");
    }
}

/// 2. Large dirty burst (> 4096 dirty pages, 5000 pages = ~20 MiB) verifying zero
///    lost dirty pages and exercising transparent `KVM_EXIT_DIRTY_RING_FULL`
///    handling inside `KvmPlatform::run`.
#[test]
fn kvm_x86_64_dirty_tracking_large_burst_over_ring_capacity() {
    let Some(probe) = try_kvm() else {
        return;
    };
    let modes = if probe.dirty_mode() == KvmDirtyMode::DirtyRing {
        vec![KvmDirtyMode::DirtyRing, KvmDirtyMode::LegacyBitmap]
    } else {
        vec![KvmDirtyMode::LegacyBitmap]
    };
    drop(probe);

    const BURST_PAGES: usize = 5000;
    const DATA_LEN: usize = 20 * 1024 * 1024; // 5120 pages (10 x 2 MiB)

    for mode in modes {
        let host = LinuxHost::new();
        let kvm =
            KvmPlatform::with_registry_and_dirty_mode(host.registry(), mode).expect("KvmPlatform");

        let code_reg = host.alloc_backing(PAGE).expect("alloc code");
        write_bytes(code_reg.base, 0, &DIRTY_LOOP_CODE);
        let data_reg = host.alloc_backing(DATA_LEN).expect("alloc 20 MiB data");

        let space = kvm.new_address_space().expect("new_address_space");
        let vcpu = kvm
            .new_vcpu(&VcpuConfig {
                id: VcpuId(0),
                ..Default::default()
            })
            .expect("new_vcpu");

        let code_va = 0x0040_0000u64;
        let data_va = 0x0080_0000u64;
        kvm.map(
            space,
            GuestRange::new(code_va, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: code_reg.id,
                offset: 0,
                len: PAGE_SIZE,
            }),
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
        kvm.map(
            space,
            GuestRange::new(data_va, DATA_LEN as u64),
            MapSource::Extents(ExtentRun {
                region: data_reg.id,
                offset: 0,
                len: DATA_LEN as u64,
            }),
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map 20 MiB data");

        // Warm up `code_reg` NPT entry before opening the dirty-tracking window.
        let mut warm = X86_64::init_user_regs(code_va, 0x0041_0000);
        warm.rsi = 0;
        assert_eq!(kvm.run(vcpu, space, &mut warm).unwrap(), Exit::Syscall);

        kvm.set_dirty_tracking(true)
            .expect("set_dirty_tracking(true)");

        // Single guest run writes 5000 contiguous pages (exceeds 4096-entry dirty ring,
        // forcing at least one transparent KVM_EXIT_DIRTY_RING_FULL drain & resume).
        let mut regs = X86_64::init_user_regs(code_va, 0x0041_0000);
        regs.rdi = data_va + 17 * PAGE_SIZE;
        regs.rsi = BURST_PAGES as u64;
        regs.rdx = PAGE_SIZE;
        regs.rcx = 0x5a;
        assert_eq!(kvm.run(vcpu, space, &mut regs).unwrap(), Exit::Syscall);
        assert_eq!(
            regs.rsi, 0,
            "{mode:?}: guest loop must finish all {BURST_PAGES} iterations"
        );

        let dirty = kvm.take_dirty().expect("take_dirty after 5000-page burst");
        assert_eq!(
            dirty.ranges,
            vec![DirtyRange {
                region: data_reg.id,
                page_offset: 17,
                page_count: BURST_PAGES as u64,
            }],
            "{mode:?}: all {BURST_PAGES} dirty pages must be reported and coalesced with zero loss"
        );

        // Verify second drain is completely empty.
        assert!(kvm.take_dirty().unwrap().ranges.is_empty());

        kvm.set_dirty_tracking(false)
            .expect("set_dirty_tracking(false)");
        kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
        kvm.destroy_address_space(space).expect("destroy space");
        host.release_region(data_reg.id).expect("release data");
        host.release_region(code_reg.id).expect("release code");
    }
}

/// 3. Multi-vCPU concurrent dirtying + `destroy_vcpu` BEFORE `take_dirty()`
///    verifying no dirty pages from the destroyed vCPU are lost.
#[test]
fn kvm_x86_64_dirty_tracking_multi_vcpu_and_destroy_vcpu_preserves_dirty_pages() {
    let Some(probe) = try_kvm() else {
        return;
    };
    drop(probe);

    let host = LinuxHost::new();
    let kvm = Arc::new(KvmPlatform::with_registry(host.registry()).expect("KvmPlatform"));

    let code_reg = host.alloc_backing(PAGE).expect("alloc code");
    write_bytes(code_reg.base, 0, &DIRTY_LOOP_CODE);
    let data_reg = host.alloc_backing(256 * PAGE).expect("alloc 1 MiB data");

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu0 = kvm
        .new_vcpu(&VcpuConfig {
            id: VcpuId(0),
            ..Default::default()
        })
        .expect("new_vcpu 0");
    let vcpu1 = kvm
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            ..Default::default()
        })
        .expect("new_vcpu 1");

    let code_va = 0x0040_0000u64;
    let data_va = 0x0060_0000u64;
    kvm.map(
        space,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: code_reg.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    kvm.map(
        space,
        GuestRange::new(data_va, 256 * PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: data_reg.id,
            offset: 0,
            len: 256 * PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map data");

    kvm.set_dirty_tracking(true)
        .expect("set_dirty_tracking(true)");

    // Run both vCPUs concurrently: vCPU 0 writes pages 0..64, vCPU 1 writes pages 100..164.
    let kvm0 = Arc::clone(&kvm);
    let t0 = std::thread::spawn(move || {
        let mut regs = X86_64::init_user_regs(code_va, 0x0041_0000);
        regs.rdi = data_va;
        regs.rsi = 64;
        regs.rdx = PAGE_SIZE;
        regs.rcx = 0xa0;
        assert_eq!(kvm0.run(vcpu0, space, &mut regs).unwrap(), Exit::Syscall);
    });
    let kvm1 = Arc::clone(&kvm);
    let t1 = std::thread::spawn(move || {
        let mut regs = X86_64::init_user_regs(code_va, 0x0041_0000);
        regs.rdi = data_va + 100 * PAGE_SIZE;
        regs.rsi = 64;
        regs.rdx = PAGE_SIZE;
        regs.rcx = 0xb1;
        assert_eq!(kvm1.run(vcpu1, space, &mut regs).unwrap(), Exit::Syscall);
    });
    t0.join().expect("join vcpu0");
    t1.join().expect("join vcpu1");

    // Destroy vcpu1 BEFORE calling take_dirty() — its dirty pages (100..164) must NOT be lost!
    kvm.destroy_vcpu(vcpu1).expect("destroy vcpu1");

    let dirty = kvm.take_dirty().expect("take_dirty after destroy_vcpu");
    let pages = expand_dirty_ranges(&dirty.ranges, data_reg.id);
    let mut expected: Vec<u64> = (0..64).collect();
    expected.extend(100..164);
    assert_eq!(
        pages, expected,
        "dirty pages from both live vcpu0 and destroyed vcpu1 must be preserved"
    );

    kvm.set_dirty_tracking(false)
        .expect("set_dirty_tracking(false)");
    kvm.destroy_vcpu(vcpu0).expect("destroy vcpu0");
    kvm.destroy_address_space(space).expect("destroy space");
    host.release_region(data_reg.id).expect("release data");
    host.release_region(code_reg.id).expect("release code");
}

/// 4. `set_dirty_tracking(true)` -> dirty -> `set_dirty_tracking(false)` ->
///    `set_dirty_tracking(true)` -> clean `take_dirty()` returns empty (no leaked
///    stale dirty entries from rings or pending buffer).
#[test]
fn kvm_x86_64_dirty_tracking_disable_reenable_clears_stale_entries() {
    let Some(probe) = try_kvm() else {
        return;
    };
    drop(probe);

    let host = LinuxHost::new();
    let kvm = KvmPlatform::with_registry(host.registry()).expect("KvmPlatform");

    let code_reg = host.alloc_backing(PAGE).expect("alloc code");
    write_bytes(code_reg.base, 0, &DIRTY_LOOP_CODE);
    let data_reg = host.alloc_backing(64 * PAGE).expect("alloc data");

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm
        .new_vcpu(&VcpuConfig {
            id: VcpuId(0),
            ..Default::default()
        })
        .expect("new_vcpu");

    let code_va = 0x0040_0000u64;
    let data_va = 0x0060_0000u64;
    kvm.map(
        space,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: code_reg.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    kvm.map(
        space,
        GuestRange::new(data_va, 64 * PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: data_reg.id,
            offset: 0,
            len: 64 * PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map data");

    // Window 1: enable, dirty 16 pages, do NOT call take_dirty(), then disable.
    kvm.set_dirty_tracking(true)
        .expect("set_dirty_tracking(true) #1");
    let mut regs = X86_64::init_user_regs(code_va, 0x0041_0000);
    regs.rdi = data_va;
    regs.rsi = 16;
    regs.rdx = PAGE_SIZE;
    regs.rcx = 0x77;
    assert_eq!(kvm.run(vcpu, space, &mut regs).unwrap(), Exit::Syscall);

    kvm.set_dirty_tracking(false)
        .expect("set_dirty_tracking(false)");
    assert_eq!(kvm.take_dirty(), None);

    // Window 2: re-enable without any guest writes -> take_dirty() MUST be empty!
    kvm.set_dirty_tracking(true)
        .expect("set_dirty_tracking(true) #2");
    let clean = kvm
        .take_dirty()
        .expect("take_dirty after re-enable with no writes");
    assert!(
        clean.ranges.is_empty(),
        "stale dirty entries leaked across disable/re-enable: {:?}",
        clean.ranges
    );

    // Subsequent write in window 2 must still be tracked normally.
    let mut regs = X86_64::init_user_regs(code_va, 0x0041_0000);
    regs.rdi = data_va + 5 * PAGE_SIZE;
    regs.rsi = 1;
    regs.rdx = PAGE_SIZE;
    regs.rcx = 0x88;
    assert_eq!(kvm.run(vcpu, space, &mut regs).unwrap(), Exit::Syscall);
    let d = kvm.take_dirty().expect("take_dirty in window 2");
    assert_eq!(
        d.ranges,
        vec![DirtyRange {
            region: data_reg.id,
            page_offset: 5,
            page_count: 1,
        }]
    );

    kvm.set_dirty_tracking(false)
        .expect("set_dirty_tracking(false) final");
    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space).expect("destroy space");
    host.release_region(data_reg.id).expect("release data");
    host.release_region(code_reg.id).expect("release code");
}

/// 5. Continuous `dirty_tracking == true` across repeated region alloc -> map ->
///    dirty -> unmap -> release -> `take_dirty()` cycles recycles deferred
///    memslot IDs without leaking slots, returning `OutOfMemory`, or
///    misattributing pre-reclaim dirty entries to recycled slot IDs.
#[test]
fn kvm_x86_64_dirty_tracking_continuous_slot_recycling() {
    let Some(probe) = try_kvm() else {
        return;
    };
    drop(probe);

    let host = LinuxHost::new();
    let kvm = KvmPlatform::with_registry(host.registry()).expect("KvmPlatform");

    let code_reg = host.alloc_backing(PAGE).expect("alloc code");
    write_bytes(code_reg.base, 0, &DIRTY_LOOP_CODE);

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm
        .new_vcpu(&VcpuConfig {
            id: VcpuId(0),
            ..Default::default()
        })
        .expect("new_vcpu");

    let code_va = 0x0040_0000u64;
    let data_va = 0x0060_0000u64;
    let data_len = 4 * PAGE_SIZE;

    kvm.map(
        space,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: code_reg.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");

    // Warm up `code_reg` NPT entry before opening the dirty-tracking window.
    let mut warm = X86_64::init_user_regs(code_va, 0x0041_0000);
    warm.rsi = 0;
    assert_eq!(kvm.run(vcpu, space, &mut warm).unwrap(), Exit::Syscall);

    kvm.set_dirty_tracking(true)
        .expect("set_dirty_tracking(true)");

    // Phase 1: alloc -> map -> dirty -> take_dirty -> unmap -> release (64 iterations).
    for i in 0..64u64 {
        let data_reg = host.alloc_backing(4 * PAGE).expect("alloc data phase 1");
        kvm.map(
            space,
            GuestRange::new(data_va, data_len),
            MapSource::Extents(ExtentRun {
                region: data_reg.id,
                offset: 0,
                len: data_len,
            }),
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map data phase 1");

        let page_off = i % 4;
        let mut regs = X86_64::init_user_regs(code_va, 0x0041_0000);
        regs.rdi = data_va + page_off * PAGE_SIZE;
        regs.rsi = 1;
        regs.rdx = PAGE_SIZE;
        regs.rcx = 0x40 + (i & 0x3f);
        assert_eq!(kvm.run(vcpu, space, &mut regs).unwrap(), Exit::Syscall);

        let dirty = kvm.take_dirty().expect("take_dirty phase 1");
        // Ignore `code_reg` (a writable anonymous backing whose NPT entry may be
        // re-faulted after KVM zaps TDP on memslot add/delete).
        let data_ranges: Vec<_> = dirty
            .ranges
            .into_iter()
            .filter(|r| r.region != code_reg.id)
            .collect();
        assert_eq!(
            data_ranges,
            vec![DirtyRange {
                region: data_reg.id,
                page_offset: page_off,
                page_count: 1,
            }],
            "phase 1 iteration {i}: unexpected dirty ranges"
        );

        kvm.unmap(space, GuestRange::new(data_va, data_len))
            .expect("unmap data phase 1");
        host.release_region(data_reg.id)
            .expect("release data phase 1");
        assert!(
            kvm.backing_memslot_count() <= 2,
            "phase 1 iteration {i}: backing memslot leak ({})",
            kvm.backing_memslot_count()
        );
    }

    // Phase 2: alloc -> map -> dirty -> release -> unmap -> take_dirty (64 iterations).
    // Releasing before unmap triggers immediate `reclaim_released_slots()` while a
    // dirty-ring entry for the reclaimed `slot_id` is still unread in the vCPU ring;
    // `take_dirty()` must harvest and drop the released slot's entry and recycle the
    // deferred slot ID while `dirty_tracking` stays `true`.
    for i in 0..64u64 {
        let data_reg = host.alloc_backing(4 * PAGE).expect("alloc data phase 2");
        kvm.map(
            space,
            GuestRange::new(data_va, data_len),
            MapSource::Extents(ExtentRun {
                region: data_reg.id,
                offset: 0,
                len: data_len,
            }),
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map data phase 2");

        let page_off = i % 4;
        let mut regs = X86_64::init_user_regs(code_va, 0x0041_0000);
        regs.rdi = data_va + page_off * PAGE_SIZE;
        regs.rsi = 1;
        regs.rdx = PAGE_SIZE;
        regs.rcx = 0x80 + (i & 0x3f);
        assert_eq!(kvm.run(vcpu, space, &mut regs).unwrap(), Exit::Syscall);

        host.release_region(data_reg.id)
            .expect("release data phase 2");
        kvm.unmap(space, GuestRange::new(data_va, data_len))
            .expect("unmap data phase 2");
        assert_eq!(
            kvm.backing_memslot_count(),
            1,
            "phase 2 iteration {i}: released slot was not reclaimed"
        );

        let dirty = kvm.take_dirty().expect("take_dirty phase 2");
        let data_ranges: Vec<_> = dirty
            .ranges
            .into_iter()
            .filter(|r| r.region != code_reg.id)
            .collect();
        assert!(
            data_ranges.is_empty(),
            "phase 2 iteration {i}: released slot leaked dirty ranges: {:?}",
            data_ranges
        );
    }

    // Phase 3: fresh region reusing a recycled slot ID must report exact dirty page
    // with zero stale ABA attribution from prior iterations.
    let final_reg = host.alloc_backing(4 * PAGE).expect("alloc final");
    kvm.map(
        space,
        GuestRange::new(data_va, data_len),
        MapSource::Extents(ExtentRun {
            region: final_reg.id,
            offset: 0,
            len: data_len,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map final");
    let mut regs = X86_64::init_user_regs(code_va, 0x0041_0000);
    regs.rdi = data_va + 2 * PAGE_SIZE;
    regs.rsi = 1;
    regs.rdx = PAGE_SIZE;
    regs.rcx = 0xee;
    assert_eq!(kvm.run(vcpu, space, &mut regs).unwrap(), Exit::Syscall);
    let dirty = kvm.take_dirty().expect("take_dirty final");
    let data_ranges: Vec<_> = dirty
        .ranges
        .into_iter()
        .filter(|r| r.region != code_reg.id)
        .collect();
    assert_eq!(
        data_ranges,
        vec![DirtyRange {
            region: final_reg.id,
            page_offset: 2,
            page_count: 1,
        }]
    );

    kvm.set_dirty_tracking(false)
        .expect("set_dirty_tracking(false) final");
    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space).expect("destroy space");
    host.release_region(final_reg.id).expect("release final");
    host.release_region(code_reg.id).expect("release code");
}

const SYS_GETTID: c_long = 186;
const SYS_TGKILL: c_long = 234;

unsafe extern "C" {
    #[link_name = "syscall"]
    fn host_syscall(num: c_long, ...) -> c_long;
}

fn current_tid() -> c_int {
    // SAFETY: `SYS_gettid` takes no arguments and always returns the calling thread ID.
    unsafe { host_syscall(SYS_GETTID) as c_int }
}

fn send_signal_to_thread(tid: c_int, sig: c_int) {
    let pid = std::process::id() as c_int;
    // SAFETY: `SYS_tgkill` takes integer thread-group ID, thread ID, and signal number.
    unsafe {
        let _ = host_syscall(SYS_TGKILL, pid as c_long, tid as c_long, sig as c_long);
    }
}

struct SetOnDrop<'a>(&'a AtomicBool);

impl Drop for SetOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

fn read_bytes(base: usize, offset: usize, dst: &mut [u8]) {
    // SAFETY: Caller passes an active host backing mapping covering `[offset..offset + dst.len())`.
    unsafe {
        core::ptr::copy_nonoverlapping((base + offset) as *const u8, dst.as_mut_ptr(), dst.len());
    }
}

fn apply_dirty_ranges(copy: &mut [u8], base: usize, region: RegionId, ranges: &[DirtyRange]) {
    for r in ranges {
        if r.region != region {
            continue;
        }
        let start = (r.page_offset as usize) * PAGE;
        let len = (r.page_count as usize) * PAGE;
        read_bytes(base, start, &mut copy[start..start + len]);
    }
}

#[test]
fn kvm_take_dirty_survives_signals_during_the_ring_reset() {
    let Some(probe) = try_kvm() else {
        return;
    };
    if probe.dirty_mode() != KvmDirtyMode::DirtyRing {
        eprintln!(
            "skipping KVM dirty-ring test: host KVM dirty mode is {:?}, not DirtyRing",
            probe.dirty_mode()
        );
        return;
    }
    drop(probe);

    run_bounded(Duration::from_secs(20), move |note| {
        const TARGET_PAGES: usize = 3000;
        const FIRST_TARGET_PAGE: usize = 17;
        const DATA_LEN: usize = 16 * 1024 * 1024; // 4096 pages (8 x 2 MiB)

        let host = LinuxHost::new();
        let kvm =
            KvmPlatform::with_registry_and_dirty_mode(host.registry(), KvmDirtyMode::DirtyRing)
                .expect("KvmPlatform(DirtyRing)");

        let code_reg = host.alloc_backing(PAGE).expect("alloc code");
        write_bytes(code_reg.base, 0, &DIRTY_LOOP_CODE);
        let data_reg = host.alloc_backing(DATA_LEN).expect("alloc 16 MiB data");

        let space = kvm.new_address_space().expect("new_address_space");
        let vcpu = kvm
            .new_vcpu(&VcpuConfig {
                id: VcpuId(0),
                ..Default::default()
            })
            .expect("new_vcpu");

        let code_va = 0x0040_0000u64;
        let data_va = 0x0080_0000u64;
        kvm.map(
            space,
            GuestRange::new(code_va, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: code_reg.id,
                offset: 0,
                len: PAGE_SIZE,
            }),
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
        kvm.map(
            space,
            GuestRange::new(data_va, DATA_LEN as u64),
            MapSource::Extents(ExtentRun {
                region: data_reg.id,
                offset: 0,
                len: DATA_LEN as u64,
            }),
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map 16 MiB data");

        let mut warm = X86_64::init_user_regs(code_va, 0x0041_0000);
        warm.rsi = 0;
        assert_eq!(kvm.run(vcpu, space, &mut warm).unwrap(), Exit::Syscall);

        kvm.set_dirty_tracking(true)
            .expect("set_dirty_tracking(true)");

        let mut copy = vec![0u8; DATA_LEN];
        read_bytes(data_reg.base, 0, &mut copy);

        note("pass 1: guest writes 3000 pages".into());
        let mut regs1 = X86_64::init_user_regs(code_va, 0x0041_0000);
        regs1.rdi = data_va + (FIRST_TARGET_PAGE as u64) * PAGE_SIZE;
        regs1.rsi = TARGET_PAGES as u64;
        regs1.rdx = PAGE_SIZE;
        regs1.rcx = 0x11;
        assert_eq!(kvm.run(vcpu, space, &mut regs1).unwrap(), Exit::Syscall);
        assert_eq!(regs1.rsi, 0, "pass 1 must write all {TARGET_PAGES} pages");

        note("take_dirty under SIGUSR1 storm".into());
        let target_tid = current_tid();
        let stop_storm = AtomicBool::new(false);
        let signals_sent = AtomicU64::new(0);
        let dirty1 = std::thread::scope(|s| {
            let storm = s.spawn(|| {
                while !stop_storm.load(Ordering::Relaxed) {
                    send_signal_to_thread(target_tid, SIGUSR1);
                    signals_sent.fetch_add(1, Ordering::Release);
                }
            });
            let _stop_storm = SetOnDrop(&stop_storm);

            let wait_deadline = Instant::now() + Duration::from_secs(2);
            while signals_sent.load(Ordering::Acquire) < 32 && Instant::now() < wait_deadline {
                std::thread::yield_now();
            }
            assert!(
                signals_sent.load(Ordering::Acquire) >= 32,
                "signal storm thread did not start"
            );

            let dirty = kvm.take_dirty().expect("take_dirty under SIGUSR1 storm");

            stop_storm.store(true, Ordering::Release);
            storm.join().expect("storm thread panicked");
            dirty
        });
        apply_dirty_ranges(&mut copy, data_reg.base, data_reg.id, &dirty1.ranges);

        note("pass 2: guest overwrites the same 3000 pages".into());
        let mut regs2 = X86_64::init_user_regs(code_va, 0x0041_0000);
        regs2.rdi = data_va + (FIRST_TARGET_PAGE as u64) * PAGE_SIZE;
        regs2.rsi = TARGET_PAGES as u64;
        regs2.rdx = PAGE_SIZE;
        regs2.rcx = 0x22;
        assert_eq!(kvm.run(vcpu, space, &mut regs2).unwrap(), Exit::Syscall);
        assert_eq!(regs2.rsi, 0, "pass 2 must write all {TARGET_PAGES} pages");

        note("final take_dirty".into());
        let dirty2 = kvm.take_dirty().expect("final take_dirty");
        apply_dirty_ranges(&mut copy, data_reg.base, data_reg.id, &dirty2.ranges);

        let mut actual = vec![0u8; DATA_LEN];
        read_bytes(data_reg.base, 0, &mut actual);
        if copy != actual {
            let total_pages = DATA_LEN / PAGE;
            let mismatched_pages: usize = (0..total_pages)
                .filter(|&p| {
                    let s = p * PAGE;
                    copy[s..s + PAGE] != actual[s..s + PAGE]
                })
                .count();
            let target_mismatched: usize = (FIRST_TARGET_PAGE..FIRST_TARGET_PAGE + TARGET_PAGES)
                .filter(|&p| {
                    let s = p * PAGE;
                    copy[s..s + PAGE] != actual[s..s + PAGE]
                })
                .count();
            panic!(
                "monitor copy diverged from guest memory: {mismatched_pages} mismatched pages total \
                 ({target_mismatched}/{TARGET_PAGES} target pages lost; \
                 dirty1_pages={}, dirty2_pages={})",
                expand_dirty_ranges(&dirty1.ranges, data_reg.id).len(),
                expand_dirty_ranges(&dirty2.ranges, data_reg.id).len(),
            );
        }

        kvm.set_dirty_tracking(false)
            .expect("set_dirty_tracking(false)");
        kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
        kvm.destroy_address_space(space).expect("destroy space");
        host.release_region(data_reg.id).expect("release data");
        host.release_region(code_reg.id).expect("release code");
    });
}
