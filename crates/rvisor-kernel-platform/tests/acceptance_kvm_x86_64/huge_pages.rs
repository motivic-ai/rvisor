use crate::harness::*;

#[test]
fn kvm_x86_64_huge_2m_mapping_execution_protect_unmap_and_reclaim() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let host = LinuxHost::new();

    // Register a small 4 KiB backing first so `MemSlots::alloc_gpa` must align
    // the subsequent 4 MiB backing up to a 2 MiB GPA boundary.
    let small_reg = host.alloc_backing(PAGE).expect("alloc 4 KiB backing");
    let huge_reg = host
        .alloc_backing(2 * HUGE_2M)
        .expect("alloc 4 MiB backing");

    // Place small guest helper stubs in `small_reg`:
    // +0x00: write `rsi` to `[rdi]`, then `syscall` (`48 89 37 0f 05`)
    write_bytes(small_reg.base, 0x00, &[0x48, 0x89, 0x37, 0x0f, 0x05]);
    // +0x10: read `r12 = [rdi]`, then `syscall` (`4c 8b 27 0f 05`)
    write_bytes(small_reg.base, 0x10, &[0x4c, 0x8b, 0x27, 0x0f, 0x05]);

    // Also place an executable stub inside the first 2 MiB huge page itself
    // (+0x00: `mov qword ptr [rdi], rsi; mov r12, [rdx]; syscall`).
    write_bytes(
        huge_reg.base,
        0x00,
        &[0x48, 0x89, 0x37, 0x4c, 0x8b, 0x22, 0x0f, 0x05],
    );
    write_u64(huge_reg.base, HUGE_2M + 0x10_1000, 0xdead_beef_cafe_2222);

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let small_va = 0x0040_0000u64;
    let huge_va = 0x0200_0000u64; // 2 MiB aligned

    kvm.map(
        space,
        GuestRange::new(small_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: small_reg.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map small code");
    kvm.map(
        space,
        GuestRange::new(huge_va, 2 * HUGE_2M_U64),
        MapSource::Extents(ExtentRun {
            region: huge_reg.id,
            offset: 0,
            len: 2 * HUGE_2M_U64,
        }),
        Prot::READ.union(Prot::WRITE).union(Prot::EXEC),
    )
    .expect("map 4 MiB huge backing");

    // 1. Verify 2 MiB leaf PDEs were installed directly (ZERO PT pages allocated for the 4 MiB range).
    let stats = kvm.page_table_stats(space).expect("page_table_stats");
    assert_eq!(
        stats,
        KvmPageTableStats {
            huge_pdes: 2,
            small_ptes: 1,
            // 1 PML4 + 1 PDPT + 1 PD + 1 PT (for `small_va` only) = 4
            pt_pages: 4,
        },
        "4 MiB aligned mapping must use 2 huge PDEs and zero extra PT pages"
    );

    // 2. Execute directly from the first 2 MiB huge page, writing into page 511 of huge page 0
    //    and reading from page 257 of huge page 1.
    let mut regs = X86_64::init_user_regs(huge_va, huge_va + HUGE_2M_U64 - 8);
    regs.rdi = huge_va + 0x1f_f000;
    regs.rsi = 0x1122_3344_5566_7788;
    regs.rdx = huge_va + HUGE_2M_U64 + 0x10_1000;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs)
            .expect("exec inside huge page"),
        Exit::Syscall
    );
    assert_eq!(regs.r12, 0xdead_beef_cafe_2222);
    assert_eq!(read_u64(huge_reg.base, 0x1f_f000), 0x1122_3344_5566_7788);

    // 3. Full-2 MiB protect -> Prot::READ must update the single huge PDE in place (zero split).
    let second_huge_va = huge_va + HUGE_2M_U64;
    kvm.protect(
        space,
        GuestRange::new(second_huge_va, HUGE_2M_U64),
        Prot::READ,
    )
    .expect("protect second huge page RO");
    assert_eq!(
        kvm.page_table_stats(space).expect("stats after RO"),
        stats,
        "full-2 MiB protect must not split huge PDE"
    );

    // Write to RO huge page -> precise #PF(WRITE); read succeeds.
    regs.rip = small_va;
    regs.rdi = second_huge_va + 0x10_1000;
    regs.rsi = 0x9999;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs)
            .expect("write to RO huge page"),
        Exit::Fault {
            addr: second_huge_va + 0x10_1000,
            access: Access::WRITE,
        }
    );
    regs.rip = small_va + 0x10;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs)
            .expect("read from RO huge page"),
        Exit::Syscall
    );
    assert_eq!(regs.r12, 0xdead_beef_cafe_2222);

    // 4. Full-2 MiB protect -> Prot::NONE preserves huge PDE without splitting, faults on read,
    //    and restoring RW makes writes succeed again.
    kvm.protect(
        space,
        GuestRange::new(second_huge_va, HUGE_2M_U64),
        Prot::NONE,
    )
    .expect("protect second huge page NONE");
    assert_eq!(
        kvm.page_table_stats(space).expect("stats after NONE"),
        stats,
        "Prot::NONE huge PDE must remain tracked as huge_pde"
    );
    regs.rip = small_va + 0x10;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs)
            .expect("read from NONE huge page"),
        Exit::Fault {
            addr: second_huge_va + 0x10_1000,
            access: Access::READ,
        }
    );

    kvm.protect(
        space,
        GuestRange::new(second_huge_va, HUGE_2M_U64),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("restore second huge page RW");
    regs.rip = small_va;
    regs.rsi = 0xfeed_face_0000_2222;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs)
            .expect("write after RW restore"),
        Exit::Syscall
    );
    assert_eq!(
        read_u64(huge_reg.base, HUGE_2M + 0x10_1000),
        0xfeed_face_0000_2222
    );

    // 5. Full-2 MiB unmap clears the second huge PDE cleanly.
    kvm.unmap(space, GuestRange::new(second_huge_va, HUGE_2M_U64))
        .expect("unmap second huge page");
    assert_eq!(
        kvm.page_table_stats(space).expect("stats after unmap"),
        KvmPageTableStats {
            huge_pdes: 1,
            small_ptes: 1,
            pt_pages: 4,
        }
    );
    regs.rip = small_va + 0x10;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs)
            .expect("read unmapped huge page"),
        Exit::Fault {
            addr: second_huge_va + 0x10_1000,
            access: Access::READ,
        }
    );

    // 6. Leave the first 2 MiB huge page as `Prot::NONE`, release the backing in `LinuxHost`,
    //    and destroy `space`: `free_user_page_tables` must account all 512 mapped_pages of the
    //    `Prot::NONE` huge PDE so the backing memslot is reclaimed immediately.
    kvm.protect(space, GuestRange::new(huge_va, HUGE_2M_U64), Prot::NONE)
        .expect("protect first huge page NONE");
    let slots_before = kvm.backing_memslot_count();
    host.release_region(huge_reg.id).expect("release huge_reg");
    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space)
        .expect("destroy_address_space");
    assert!(
        kvm.backing_memslot_count() < slots_before,
        "Prot::NONE 2 MiB huge PDE must drop all 512 mapped_pages on destroy_address_space"
    );

    host.release_region(small_reg.id)
        .expect("release small_reg");
}

#[test]
fn kvm_x86_64_huge_2m_transparent_split_on_sub_2m_protect_unmap_remap_and_promote() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let host = LinuxHost::new();
    let code_reg = host.alloc_backing(PAGE).expect("alloc code");
    let huge_reg = host.alloc_backing(3 * HUGE_2M).expect("alloc 6 MiB huge");
    let patch_reg = host.alloc_backing(PAGE).expect("alloc 4 KiB override");

    // +0x00: write `rsi` to `[rdi]`, then `syscall`
    write_bytes(code_reg.base, 0x00, &[0x48, 0x89, 0x37, 0x0f, 0x05]);
    // +0x10: read `r12 = [rdi]`, then `syscall`
    write_bytes(code_reg.base, 0x10, &[0x4c, 0x8b, 0x27, 0x0f, 0x05]);

    // Distinct sentinels in the third huge page (pages 4, 5, 6) and in `patch_reg`.
    write_u64(huge_reg.base, 2 * HUGE_2M + 4 * PAGE, 0x4444_0000);
    write_u64(huge_reg.base, 2 * HUGE_2M + 5 * PAGE, 0x5555_0000);
    write_u64(huge_reg.base, 2 * HUGE_2M + 6 * PAGE, 0x6666_0000);
    write_u64(patch_reg.base, 0, 0xaaaa_bbbb_cccc_dddd);

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let code_va = 0x0040_0000u64;
    let base_va = 0x0200_0000u64;
    let va0 = base_va;
    let va1 = base_va + HUGE_2M_U64;
    let va2 = base_va + 2 * HUGE_2M_U64;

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
        GuestRange::new(base_va, 3 * HUGE_2M_U64),
        MapSource::Extents(ExtentRun {
            region: huge_reg.id,
            offset: 0,
            len: 3 * HUGE_2M_U64,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map 6 MiB huge");

    assert_eq!(
        kvm.page_table_stats(space).expect("initial stats"),
        KvmPageTableStats {
            huge_pdes: 3,
            small_ptes: 1,
            pt_pages: 4,
        }
    );

    let mut regs = X86_64::init_user_regs(code_va, base_va + PAGE_SIZE);

    // 1. Sub-2 MiB protect of page 10 inside `va0` -> transparent split into 512 4 KiB PTEs.
    kvm.protect(
        space,
        GuestRange::new(va0 + 10 * PAGE_SIZE, PAGE_SIZE),
        Prot::READ,
    )
    .expect("sub-2M protect");
    assert_eq!(
        kvm.page_table_stats(space)
            .expect("stats after split protect"),
        KvmPageTableStats {
            huge_pdes: 2,
            small_ptes: 1 + 512,
            pt_pages: 5,
        }
    );

    // Page 10 faults on write; neighbors (0, 9, 11, 511) remain writable.
    regs.rip = code_va;
    regs.rdi = va0 + 10 * PAGE_SIZE;
    regs.rsi = 0x1010;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("write page 10"),
        Exit::Fault {
            addr: va0 + 10 * PAGE_SIZE,
            access: Access::WRITE,
        }
    );
    for page_idx in [0u64, 9, 11, 511] {
        regs.rip = code_va;
        regs.rdi = va0 + page_idx * PAGE_SIZE;
        regs.rsi = 0x1000 + page_idx;
        assert_eq!(
            kvm.run(vcpu, space, &mut regs).expect("write neighbor"),
            Exit::Syscall
        );
        assert_eq!(
            read_u64(huge_reg.base, (page_idx as usize) * PAGE),
            0x1000 + page_idx
        );
    }

    // 2. Sub-2 MiB unmap of page 20 inside `va1` -> transparent split + 1 cleared PTE.
    kvm.unmap(space, GuestRange::new(va1 + 20 * PAGE_SIZE, PAGE_SIZE))
        .expect("sub-2M unmap");
    assert_eq!(
        kvm.page_table_stats(space)
            .expect("stats after split unmap"),
        KvmPageTableStats {
            huge_pdes: 1,
            small_ptes: 1 + 512 + 511,
            pt_pages: 6,
        }
    );
    regs.rip = code_va + 0x10;
    regs.rdi = va1 + 20 * PAGE_SIZE;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs)
            .expect("read unmapped page 20"),
        Exit::Fault {
            addr: va1 + 20 * PAGE_SIZE,
            access: Access::READ,
        }
    );
    for page_idx in [0u64, 19, 21, 511] {
        regs.rip = code_va;
        regs.rdi = va1 + page_idx * PAGE_SIZE;
        regs.rsi = 0x2000 + page_idx;
        assert_eq!(
            kvm.run(vcpu, space, &mut regs).expect("write va1 neighbor"),
            Exit::Syscall
        );
        assert_eq!(
            read_u64(huge_reg.base, HUGE_2M + (page_idx as usize) * PAGE),
            0x2000 + page_idx
        );
    }

    // 3. Sub-2 MiB map overriding page 5 inside `va2` -> transparent split + new backing at page 5.
    kvm.map(
        space,
        GuestRange::new(va2 + 5 * PAGE_SIZE, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: patch_reg.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ,
    )
    .expect("sub-2M map override");
    assert_eq!(
        kvm.page_table_stats(space).expect("stats after split map"),
        KvmPageTableStats {
            huge_pdes: 0,
            small_ptes: 1 + 512 + 511 + 512,
            pt_pages: 7,
        }
    );
    for (page_idx, expected) in [
        (4u64, 0x4444_0000u64),
        (5, 0xaaaa_bbbb_cccc_dddd),
        (6, 0x6666_0000),
    ] {
        regs.rip = code_va + 0x10;
        regs.rdi = va2 + page_idx * PAGE_SIZE;
        assert_eq!(
            kvm.run(vcpu, space, &mut regs).expect("read va2"),
            Exit::Syscall
        );
        assert_eq!(regs.r12, expected);
    }

    // 4. Promote split 4 KiB region `va0` back to a 2 MiB huge PDE: old PT page must be retired.
    kvm.map(
        space,
        GuestRange::new(va0, HUGE_2M_U64),
        MapSource::Extents(ExtentRun {
            region: huge_reg.id,
            offset: 0,
            len: HUGE_2M_U64,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("promote va0 back to huge PDE");
    assert_eq!(
        kvm.page_table_stats(space).expect("stats after promote"),
        KvmPageTableStats {
            huge_pdes: 1,
            small_ptes: 1 + 511 + 512,
            pt_pages: 6,
        }
    );
    // Page 10 is writable again after promotion.
    regs.rip = code_va;
    regs.rdi = va0 + 10 * PAGE_SIZE;
    regs.rsi = 0x7777;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs)
            .expect("write promoted page 10"),
        Exit::Syscall
    );
    assert_eq!(read_u64(huge_reg.base, 10 * PAGE), 0x7777);

    // 5. Full-2 MiB unmap of split 4 KiB region `va1` retires its PT page cleanly.
    kvm.unmap(space, GuestRange::new(va1, HUGE_2M_U64))
        .expect("full 2 MiB unmap of split va1");
    assert_eq!(
        kvm.page_table_stats(space).expect("stats after bulk unmap"),
        KvmPageTableStats {
            huge_pdes: 1,
            small_ptes: 1 + 512,
            pt_pages: 5,
        }
    );

    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(patch_reg.id).expect("release patch");
    host.release_region(huge_reg.id).expect("release huge");
    host.release_region(code_reg.id).expect("release code");
}

#[test]
fn kvm_x86_64_huge_2m_dirty_tracking_and_readonly_private_file_invariant() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let host = LinuxHost::new();
    let code_reg = host.alloc_backing(PAGE).expect("alloc code");
    let huge_reg = host.alloc_backing(HUGE_2M).expect("alloc 2 MiB huge");

    // +0x00: read `r12 = [rdi]`, then `syscall`
    write_bytes(code_reg.base, 0x00, &[0x4c, 0x8b, 0x27, 0x0f, 0x05]);
    // +0x10: write 1 to `[rdi + 0x10_1000]` (page 257) and 2 to `[rdi + 0x1f_f000]` (page 511),
    //        then `syscall`.
    let write_two: &[u8] = &[
        0x48, 0xc7, 0x87, 0x00, 0x10, 0x10, 0x00, 0x01, 0x00, 0x00,
        0x00, // mov qword [rdi+0x101000], 1
        0x48, 0xc7, 0x87, 0x00, 0xf0, 0x1f, 0x00, 0x02, 0x00, 0x00,
        0x00, // mov qword [rdi+0x1ff000], 2
        0x0f, 0x05, // syscall
    ];
    write_bytes(code_reg.base, 0x10, write_two);

    // Create a 2 MiB read-only file backing for testing the RO invariant on huge PDEs.
    let tmp = temp_dir("huge-ro");
    let file_path = tmp.path().join("ro_2m.bin");
    {
        let mut f = File::create(&file_path).expect("create ro file");
        let mut data = vec![0u8; HUGE_2M];
        data[0..8].copy_from_slice(&0x1234_5678_9abc_def0u64.to_le_bytes());
        data[0x1f_f000..0x1f_f008].copy_from_slice(&0x0fed_cba9_8765_4321u64.to_le_bytes());
        f.write_all(&data).expect("write ro 2 MiB file");
    }
    let ro_source = host
        .register_readonly_file(File::open(&file_path).expect("open ro file"))
        .expect("register ro source");
    let ro_reg = host
        .map_readonly_private(ro_source, 0, HUGE_2M)
        .expect("map_readonly_private 2 MiB");

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let code_va = 0x0040_0000u64;
    let rw_huge_va = 0x0200_0000u64;
    let ro_huge_va = 0x0220_0000u64;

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
        GuestRange::new(rw_huge_va, HUGE_2M_U64),
        MapSource::Extents(ExtentRun {
            region: huge_reg.id,
            offset: 0,
            len: HUGE_2M_U64,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map rw huge");
    kvm.map(
        space,
        GuestRange::new(ro_huge_va, HUGE_2M_U64),
        MapSource::Extents(ExtentRun {
            region: ro_reg.id,
            offset: 0,
            len: HUGE_2M_U64,
        }),
        Prot::READ,
    )
    .expect("map ro huge");

    assert_eq!(
        kvm.page_table_stats(space).expect("stats"),
        KvmPageTableStats {
            huge_pdes: 2,
            small_ptes: 1,
            pt_pages: 4,
        }
    );

    // 1. Verify guest reads from the 2 MiB read-only PrivateFile huge PDE.
    let mut regs = X86_64::init_user_regs(code_va, rw_huge_va + PAGE_SIZE);
    regs.rdi = ro_huge_va + 0x1f_f000;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("read ro huge tail"),
        Exit::Syscall
    );
    assert_eq!(regs.r12, 0x0fed_cba9_8765_4321);

    // 2. Reject writable protect on RO huge PDE (both full-2 MiB and sub-2 MiB, and after Prot::NONE).
    assert_eq!(
        kvm.protect(
            space,
            GuestRange::new(ro_huge_va, HUGE_2M_U64),
            Prot::READ.union(Prot::WRITE)
        ),
        Err(PlatformError::InvalidArgument)
    );
    assert_eq!(
        kvm.protect(
            space,
            GuestRange::new(ro_huge_va + PAGE_SIZE, PAGE_SIZE),
            Prot::READ.union(Prot::WRITE)
        ),
        Err(PlatformError::InvalidArgument)
    );
    kvm.protect(space, GuestRange::new(ro_huge_va, HUGE_2M_U64), Prot::NONE)
        .expect("protect ro huge NONE");
    assert_eq!(
        kvm.protect(
            space,
            GuestRange::new(ro_huge_va, HUGE_2M_U64),
            Prot::READ.union(Prot::WRITE)
        ),
        Err(PlatformError::InvalidArgument),
        "PTE_SW_BACKING_WRITABLE == 0 must survive Prot::NONE on a 2 MiB huge PDE"
    );
    // Still unsplit after rejected write attempts!
    assert_eq!(kvm.page_table_stats(space).expect("stats").huge_pdes, 2);

    // 3. KVM_GET_DIRTY_LOG tracks exact 4 KiB dirty pages beneath a 2 MiB guest leaf PDE.
    regs.rip = code_va;
    regs.rdi = rw_huge_va;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("warmup read"),
        Exit::Syscall
    );
    kvm.set_dirty_tracking(true)
        .expect("set_dirty_tracking(true)");
    regs.rip = code_va + 0x10;
    regs.rdi = rw_huge_va;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs)
            .expect("write two pages in huge PDE"),
        Exit::Syscall
    );

    let dirty = kvm.take_dirty().expect("take_dirty");
    assert_eq!(
        dirty.ranges,
        vec![
            DirtyRange {
                region: huge_reg.id,
                page_offset: 257,
                page_count: 1,
            },
            DirtyRange {
                region: huge_reg.id,
                page_offset: 511,
                page_count: 1,
            },
        ],
        "KVM_GET_DIRTY_LOG must report exact 4 KiB dirty pages inside a 2 MiB guest PDE"
    );

    kvm.set_dirty_tracking(false)
        .expect("set_dirty_tracking(false)");
    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(ro_reg.id).expect("release ro_reg");
    host.unregister_source(ro_source)
        .expect("unregister ro_source");
    host.release_region(huge_reg.id).expect("release huge_reg");
    host.release_region(code_reg.id).expect("release code_reg");
}

#[test]
fn kvm_x86_64_huge_2m_edge_cases_prot_none_split_ro_split_and_mixed_alignment() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let host = LinuxHost::new();
    let code_reg = host.alloc_backing(PAGE).expect("alloc code");
    // 6 MiB backing to exercise mixed unaligned lead + aligned 2 MiB middle + trailing 4 KiB
    // AND unaligned `run.offset` fallback.
    let big_reg = host.alloc_backing(3 * HUGE_2M).expect("alloc 6 MiB");

    // +0x00: write `rsi` to `[rdi]`, then `syscall`
    write_bytes(code_reg.base, 0x00, &[0x48, 0x89, 0x37, 0x0f, 0x05]);
    // +0x10: read `r12 = [rdi]`, then `syscall`
    write_bytes(code_reg.base, 0x10, &[0x4c, 0x8b, 0x27, 0x0f, 0x05]);

    write_u64(big_reg.base, 0, 0x1111_aaaa);
    write_u64(big_reg.base, 10 * PAGE, 0x2222_bbbb);
    write_u64(big_reg.base, 20 * PAGE, 0x3333_cccc);

    // 2 MiB read-only PrivateFile backing for RO-split invariant test.
    let tmp = temp_dir("huge-ro-split");
    let ro_path = tmp.path().join("ro_split.bin");
    {
        let mut f = File::create(&ro_path).expect("create ro file");
        let mut data = vec![0u8; HUGE_2M];
        data[0..8].copy_from_slice(&0x5555_6666_7777_8888u64.to_le_bytes());
        f.write_all(&data).expect("write ro 2 MiB");
    }
    let ro_src = host
        .register_readonly_file(File::open(&ro_path).expect("open ro file"))
        .expect("register ro source");
    let ro_reg = host
        .map_readonly_private(ro_src, 0, HUGE_2M)
        .expect("map_readonly_private");

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let code_va = 0x0040_0000u64;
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

    let mut regs = X86_64::init_user_regs(code_va, 0x0200_1000);

    // 1. Sub-2 MiB split of a `Prot::NONE` 2 MiB huge PDE:
    //    Map 2 MiB RW -> protect full 2 MiB to NONE -> sub-2M protect page 10 to READ ->
    //    sub-2M unmap page 20. Sibling pages must remain NONE (fault on read), page 10
    //    readable, and destroy_address_space must reclaim all remaining mapped pages cleanly.
    let none_va = 0x0200_0000u64;
    kvm.map(
        space,
        GuestRange::new(none_va, HUGE_2M_U64),
        MapSource::Extents(ExtentRun {
            region: big_reg.id,
            offset: 0,
            len: HUGE_2M_U64,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map none_va");
    kvm.protect(space, GuestRange::new(none_va, HUGE_2M_U64), Prot::NONE)
        .expect("protect none_va NONE");
    assert_eq!(kvm.page_table_stats(space).expect("stats").huge_pdes, 1);

    kvm.protect(
        space,
        GuestRange::new(none_va + 10 * PAGE_SIZE, PAGE_SIZE),
        Prot::READ,
    )
    .expect("split Prot::NONE huge PDE via sub-2M protect");
    assert_eq!(
        kvm.page_table_stats(space).expect("stats after NONE split"),
        KvmPageTableStats {
            huge_pdes: 0,
            small_ptes: 1 + 512,
            pt_pages: 5,
        }
    );
    // Page 10 is readable; sibling page 0 remains Prot::NONE.
    regs.rip = code_va + 0x10;
    regs.rdi = none_va + 10 * PAGE_SIZE;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("read page 10"),
        Exit::Syscall
    );
    assert_eq!(regs.r12, 0x2222_bbbb);
    regs.rip = code_va + 0x10;
    regs.rdi = none_va;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs)
            .expect("read NONE sibling 0"),
        Exit::Fault {
            addr: none_va,
            access: Access::READ,
        }
    );
    // Sub-2M unmap on another page inside the split Prot::NONE region drops count to 511.
    kvm.unmap(space, GuestRange::new(none_va + 20 * PAGE_SIZE, PAGE_SIZE))
        .expect("unmap page 20");
    assert_eq!(
        kvm.page_table_stats(space).expect("stats").small_ptes,
        1 + 511
    );
    // Also test direct sub-2M `unmap` of a `Prot::NONE` huge PDE without prior protect split.
    kvm.map(
        space,
        GuestRange::new(none_va, HUGE_2M_U64),
        MapSource::Extents(ExtentRun {
            region: big_reg.id,
            offset: 0,
            len: HUGE_2M_U64,
        }),
        Prot::NONE,
    )
    .expect("remap none_va NONE huge");
    assert_eq!(kvm.page_table_stats(space).expect("stats").huge_pdes, 1);
    kvm.unmap(space, GuestRange::new(none_va + 5 * PAGE_SIZE, PAGE_SIZE))
        .expect("split Prot::NONE huge PDE via sub-2M unmap");
    assert_eq!(kvm.page_table_stats(space).expect("stats").huge_pdes, 0);
    assert_eq!(
        kvm.page_table_stats(space).expect("stats").small_ptes,
        1 + 511
    );

    // 2. Read-only PrivateFile 2 MiB huge PDE: `PTE_SW_BACKING_WRITABLE == 0` must survive
    //    sub-2M split (both on the Prot::NONE target page and on untouched sibling pages).
    let ro_va = 0x0220_0000u64;
    kvm.map(
        space,
        GuestRange::new(ro_va, HUGE_2M_U64),
        MapSource::Extents(ExtentRun {
            region: ro_reg.id,
            offset: 0,
            len: HUGE_2M_U64,
        }),
        Prot::READ,
    )
    .expect("map ro huge");
    assert_eq!(kvm.page_table_stats(space).expect("stats").huge_pdes, 1);
    kvm.protect(
        space,
        GuestRange::new(ro_va + 7 * PAGE_SIZE, PAGE_SIZE),
        Prot::NONE,
    )
    .expect("split RO huge via sub-2M NONE");
    assert_eq!(kvm.page_table_stats(space).expect("stats").huge_pdes, 0);
    assert_eq!(
        kvm.protect(
            space,
            GuestRange::new(ro_va + 7 * PAGE_SIZE, PAGE_SIZE),
            Prot::READ.union(Prot::WRITE),
        ),
        Err(PlatformError::InvalidArgument),
        "split Prot::NONE page from RO huge PDE must reject Prot::WRITE"
    );
    assert_eq!(
        kvm.protect(
            space,
            GuestRange::new(ro_va, PAGE_SIZE),
            Prot::READ.union(Prot::WRITE),
        ),
        Err(PlatformError::InvalidArgument),
        "untouched sibling page from split RO huge PDE must reject Prot::WRITE"
    );

    // 3. Single `map()` spanning unaligned leading 4 KiB + aligned middle 2 MiB huge PDE +
    //    trailing 4 KiB: middle 2 MiB must install a huge PDE while lead & trail use 4 KiB PTEs.
    let mixed_space = kvm.new_address_space().expect("mixed_space");
    let mixed_va = 0x0400_0000u64 - PAGE_SIZE; // 1 page before 2 MiB boundary
    let mixed_len = PAGE_SIZE + HUGE_2M_U64 + PAGE_SIZE;
    let mixed_off = HUGE_2M_U64 - PAGE_SIZE; // aligns GPA at `mixed_va + PAGE_SIZE` to 2 MiB!
    kvm.map(
        mixed_space,
        GuestRange::new(mixed_va, mixed_len),
        MapSource::Extents(ExtentRun {
            region: big_reg.id,
            offset: mixed_off,
            len: mixed_len,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map mixed lead + huge + trail");
    assert_eq!(
        kvm.page_table_stats(mixed_space).expect("mixed stats"),
        KvmPageTableStats {
            huge_pdes: 1,
            small_ptes: 2,
            // 1 PML4 + 1 PDPT + 1 PD + 2 PTs (lead & trail slots) = 5
            pt_pages: 5,
        }
    );

    // 4. 2 MiB-aligned VA with unaligned `run.offset` (+4 KiB) must fall back to 4 KiB PTEs.
    let unaligned_off_space = kvm.new_address_space().expect("unaligned_off_space");
    kvm.map(
        unaligned_off_space,
        GuestRange::new(0x0400_0000, HUGE_2M_U64),
        MapSource::Extents(ExtentRun {
            region: big_reg.id,
            offset: PAGE_SIZE,
            len: HUGE_2M_U64,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map unaligned offset");
    assert_eq!(
        kvm.page_table_stats(unaligned_off_space)
            .expect("unaligned offset stats"),
        KvmPageTableStats {
            huge_pdes: 0,
            small_ptes: 512,
            pt_pages: 4,
        }
    );

    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(unaligned_off_space)
        .expect("destroy unaligned_off_space");
    kvm.destroy_address_space(mixed_space)
        .expect("destroy mixed_space");
    let slots_before = kvm.backing_memslot_count();
    host.release_region(ro_reg.id).expect("release ro_reg");
    host.unregister_source(ro_src).expect("unregister ro_src");
    host.release_region(big_reg.id).expect("release big_reg");
    kvm.destroy_address_space(space).expect("destroy space");
    assert!(
        kvm.backing_memslot_count() < slots_before,
        "split Prot::NONE / RO huge PDEs must reclaim backing slots cleanly"
    );
    host.release_region(code_reg.id).expect("release code_reg");
}

#[test]
fn kvm_x86_64_huge_2m_concurrent_vcpu_live_split_and_promote_stress() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let kvm = Arc::new(kvm);
    let host = LinuxHost::new();
    let code_reg = host.alloc_backing(PAGE).expect("alloc code");
    let huge_reg = host.alloc_backing(HUGE_2M).expect("alloc 2 MiB");

    // Guest loop touching untouched sibling pages (page 0 and page 511) inside a 2 MiB
    // huge page while another host thread concurrently splits (`protect` / `unmap` on
    // page 100) and promotes (`map` 2 MiB) the exact same 2 MiB PDE:
    //   .loop:
    //     mov rax, [rdi]             ; 48 8b 07       (page 0)
    //     mov rbx, [rdi + 0x1ff000]  ; 48 8b 9f 00 f0 1f 00 (page 511)
    //     add r12, 1                 ; 49 83 c4 01
    //     mov [rdi + 8], r12         ; 4c 89 67 08    (host-visible progress)
    //     jmp .loop                  ; eb ec          (rel8 = -20)
    let spin_code: &[u8] = &[
        0x48, 0x8b, 0x07, // mov rax, [rdi]
        0x48, 0x8b, 0x9f, 0x00, 0xf0, 0x1f, 0x00, // mov rbx, [rdi+0x1ff000]
        0x49, 0x83, 0xc4, 0x01, // add r12, 1
        0x4c, 0x89, 0x67, 0x08, // mov [rdi+8], r12
        0xeb, 0xec, // jmp -20 (back to offset 0)
    ];
    write_bytes(code_reg.base, 0, spin_code);
    write_u64(huge_reg.base, 0, 0x1234_5678_0000_0001);
    write_u64(huge_reg.base, 0x1f_f000, 0x1234_5678_0000_0511);

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let code_va = 0x0040_0000u64;
    let huge_va = 0x0200_0000u64;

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
    let huge_src = MapSource::Extents(ExtentRun {
        region: huge_reg.id,
        offset: 0,
        len: HUGE_2M_U64,
    });
    kvm.map(
        space,
        GuestRange::new(huge_va, HUGE_2M_U64),
        huge_src,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map huge");

    let running = Arc::new(AtomicBool::new(false));
    let kvm_vcpu = Arc::clone(&kvm);
    let running_vcpu = Arc::clone(&running);

    let vcpu_thread = std::thread::spawn(move || {
        let mut regs = X86_64::init_user_regs(code_va, huge_va + PAGE_SIZE);
        regs.rdi = huge_va;
        regs.r12 = 0;
        running_vcpu.store(true, Ordering::Release);
        let exit = kvm_vcpu.run(vcpu, space, &mut regs).expect("vcpu run");
        (exit, regs)
    });

    while !running.load(Ordering::Acquire) {
        std::thread::yield_now();
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while read_u64(huge_reg.base, 8) == 0 {
        assert!(Instant::now() < deadline, "vCPU never ran the guest loop");
        std::thread::yield_now();
    }

    // Repeatedly split (2M -> 4K via sub-2M protect & unmap on page 100) and promote
    // (4K -> 2M via full-2M map) while the vCPU actively reads pages 0 and 511!
    // `SpaceQuiesceGuard` guarantees zero TLB multihit and zero spurious `#PF` on sibling pages.
    for iter in 0..25u32 {
        if iter % 2 == 0 {
            kvm.protect(
                space,
                GuestRange::new(huge_va + 100 * PAGE_SIZE, PAGE_SIZE),
                Prot::READ,
            )
            .expect("live sub-2M protect split");
        } else {
            kvm.unmap(space, GuestRange::new(huge_va + 100 * PAGE_SIZE, PAGE_SIZE))
                .expect("live sub-2M unmap split");
        }
        assert_eq!(
            kvm.page_table_stats(space).expect("split stats").huge_pdes,
            0
        );

        kvm.map(
            space,
            GuestRange::new(huge_va, HUGE_2M_U64),
            huge_src,
            Prot::READ.union(Prot::WRITE),
        )
        .expect("live 4K -> 2M promote");
        assert_eq!(
            kvm.page_table_stats(space)
                .expect("promote stats")
                .huge_pdes,
            1
        );
    }

    kvm.kick(vcpu).expect("kick vcpu");
    let (exit, regs) = vcpu_thread.join().expect("join vcpu thread");
    assert_eq!(
        exit,
        Exit::Kicked,
        "concurrent live 2 MiB <-> 4 KiB transitions must never cause spurious faults"
    );
    assert!(
        regs.r12 > 0,
        "vCPU must have executed guest loop iterations"
    );
    assert_eq!(regs.rax, 0x1234_5678_0000_0001);
    assert_eq!(regs.rbx, 0x1234_5678_0000_0511);

    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(huge_reg.id).expect("release huge");
    host.release_region(code_reg.id).expect("release code");
}
