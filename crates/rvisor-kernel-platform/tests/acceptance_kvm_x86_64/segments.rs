use crate::harness::*;

fn run_fs_or_gs_null_load_case(kvm: &KvmPlatform, host: &LinuxHost, is_gs: bool) {
    let seg_name = if is_gs { "gs" } else { "fs" };
    let seg_prefix = if is_gs { 0x65u8 } else { 0x64u8 };
    let mov_seg_ax_modrm = if is_gs { 0xe8u8 } else { 0xe0u8 };

    let backing = host.alloc_backing(3 * PAGE).expect("alloc backing");
    let sentinel = 0x1122_3344_5566_7788u64;
    write_u64(backing.base, PAGE, sentinel);

    // 1. Read seg:[0] -> r12; syscall (#1)
    // 2. xor eax, eax; mov seg, ax; syscall (#2)
    // 3. Read seg:[0] -> r13 (faults at 0 if hardware cleared base, else succeeds); syscall (#3)
    #[rustfmt::skip]
    let code: [u8; 43] = [
        seg_prefix, 0x4c, 0x8b, 0x24, 0x25, 0x00, 0x00, 0x00, 0x00, // mov r12, seg:[0]
        0xb8, 0x27, 0x00, 0x00, 0x00, // mov eax, 39 (SYS_getpid)
        0x0f, 0x05, // syscall #1
        0x31, 0xc0, // xor eax, eax
        0x8e, mov_seg_ax_modrm, // mov fs/gs, ax (null selector)
        0xb8, 0x27, 0x00, 0x00, 0x00, // mov eax, 39
        0x0f, 0x05, // syscall #2
        seg_prefix, 0x4c, 0x8b, 0x2c, 0x25, 0x00, 0x00, 0x00, 0x00, // mov r13, seg:[0]
        0xb8, 0x3c, 0x00, 0x00, 0x00, // mov eax, 60 (SYS_exit)
        0x0f, 0x05, // syscall #3
    ];
    write_bytes(backing.base, 0, &code);

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let code_va = 0x0040_0000u64;
    let tls_va = 0x0050_0000u64;
    let stack_va = 0x0060_0000u64;

    kvm.map(
        space,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    kvm.map(
        space,
        GuestRange::new(tls_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: PAGE_SIZE,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map tls");
    kvm.map(
        space,
        GuestRange::new(stack_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: 2 * PAGE_SIZE,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack");

    let mut regs = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE - 8);
    if is_gs {
        regs.gs_base = tls_va;
        regs.gs = 0;
    } else {
        X86_64::set_tls(&mut regs, tls_va);
    }

    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("run #1"),
        Exit::Syscall
    );
    assert_eq!(regs.r12, sentinel, "{seg_name}: initial seg:[0] read");
    let (sel1, base1) = if is_gs {
        (regs.gs, regs.gs_base)
    } else {
        (regs.fs, regs.fs_base)
    };
    assert_eq!(sel1, 0, "{seg_name}: initial selector");
    assert_eq!(base1, tls_va, "{seg_name}: initial base");

    // Resume across sysretq fast path into `mov seg, ax` (ax = 0) and syscall #2.
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("run #2"),
        Exit::Syscall
    );
    let (sel2, base2) = if is_gs {
        (regs.gs, regs.gs_base)
    } else {
        (regs.fs, regs.fs_base)
    };

    // Probe actual hardware base by letting the guest dereference `seg:[0]`.
    let exit3 = kvm.run(vcpu, space, &mut regs).expect("run #3");
    let hw_base = match exit3 {
        Exit::Fault {
            addr: 0,
            access: Access::READ,
        } => 0,
        Exit::Syscall if regs.r13 == sentinel => tls_va,
        other => panic!("{seg_name}: unexpected exit probing hardware base: {other:?}"),
    };
    assert_eq!(sel2, 0, "{seg_name}: selector after null mov");
    assert_eq!(
        base2, hw_base,
        "{seg_name}: syscall #2 Regs base must match hardware base after null `mov {seg_name}, ax`"
    );

    // Also verify non-null selector loads (`USER_CS` read-only code segment and `USER_DS`),
    // forcing a full sregs reload while `USER_DS` is active before clearing back to null.
    #[rustfmt::skip]
    let code2: [u8; 45] = [
        0x66, 0xb8, USER_CS as u8, 0x00, // mov ax, USER_CS (0x33)
        0x8e, mov_seg_ax_modrm, // mov fs/gs, ax
        0xb8, 0x27, 0x00, 0x00, 0x00, // mov eax, 39
        0x0f, 0x05, // syscall #1
        0x66, 0xb8, USER_DS as u8, 0x00, // mov ax, USER_DS (0x2b)
        0x8e, mov_seg_ax_modrm, // mov fs/gs, ax
        0xb8, 0x27, 0x00, 0x00, 0x00, // mov eax, 39
        0x0f, 0x05, // syscall #2
        0x31, 0xc0, // xor eax, eax
        0x66, 0x8c, mov_seg_ax_modrm, // mov ax, fs/gs
        0x49, 0x89, 0xc4, // mov r12, rax
        0x31, 0xc0, // xor eax, eax
        0x8e, mov_seg_ax_modrm, // mov fs/gs, ax (null)
        0xb8, 0x3c, 0x00, 0x00, 0x00, // mov eax, 60
        0x0f, 0x05, // syscall #3
    ];
    write_bytes(backing.base, 0, &code2);
    let mut regs2 = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE - 8);
    if is_gs {
        regs2.gs_base = tls_va;
        regs2.gs = 0;
    } else {
        X86_64::set_tls(&mut regs2, tls_va);
    }
    assert_eq!(
        kvm.run(vcpu, space, &mut regs2)
            .expect("non-null cs run #1"),
        Exit::Syscall
    );
    let (sel_cs, base_cs) = if is_gs {
        (regs2.gs, regs2.gs_base)
    } else {
        (regs2.fs, regs2.fs_base)
    };
    assert_eq!(sel_cs, USER_CS, "{seg_name}: selector after mov USER_CS");
    assert_eq!(base_cs, 0, "{seg_name}: base after mov USER_CS");

    assert_eq!(
        kvm.run(vcpu, space, &mut regs2)
            .expect("non-null ds run #2"),
        Exit::Syscall
    );
    let (sel_nn, base_nn) = if is_gs {
        (regs2.gs, regs2.gs_base)
    } else {
        (regs2.fs, regs2.fs_base)
    };
    assert_eq!(sel_nn, USER_DS, "{seg_name}: selector after mov USER_DS");
    assert_eq!(base_nn, 0, "{seg_name}: base after mov USER_DS");

    // Mutate the other base so the next run reloads sregs through `user_data_segment`.
    if is_gs {
        regs2.fs_base = tls_va;
    } else {
        regs2.gs_base = tls_va;
    }
    assert_eq!(
        kvm.run(vcpu, space, &mut regs2).expect("null clear run #3"),
        Exit::Syscall
    );
    assert_eq!(
        regs2.r12, USER_DS,
        "{seg_name}: guest readback of USER_DS after sregs reload"
    );
    let (sel_z, base_z) = if is_gs {
        (regs2.gs, regs2.gs_base)
    } else {
        (regs2.fs, regs2.fs_base)
    };
    assert_eq!(sel_z, 0, "{seg_name}: selector after clearing back to null");
    assert_eq!(base_z, 0, "{seg_name}: base after clearing back to null");

    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space).expect("destroy space");
    host.release_region(backing.id).expect("release backing");
}

#[test]
fn kvm_x86_64_ring3_fs_gs_selector_load_readback() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let host = LinuxHost::new();
    run_fs_or_gs_null_load_case(&kvm, &host, false);
    run_fs_or_gs_null_load_case(&kvm, &host, true);

    let kvm_no_sync = KvmPlatform::with_registry_without_sync_regs(host.registry())
        .expect("KvmPlatform::with_registry_without_sync_regs");
    assert!(!kvm_no_sync.has_sync_regs());
    run_fs_or_gs_null_load_case(&kvm_no_sync, &host, false);
    run_fs_or_gs_null_load_case(&kvm_no_sync, &host, true);
}

fn run_ds_es_case(kvm: &KvmPlatform, host: &LinuxHost, want_ds: u16, want_es: u16) {
    let backing = host.alloc_backing(3 * PAGE).expect("alloc backing");

    // 1. Load ds = want_ds, es = want_es; syscall #1
    // 2. Store to [rdi] (unmapped -> #PF(WRITE))
    // 3. After host maps [rdi] and changes fs_base (forcing sregs reload), read back ds/es via
    //    `mov ax, ds` / `mov bx, es` into r12/r13 and syscall #2.
    #[rustfmt::skip]
    let code: [u8; 45] = [
        0x66, 0xb8, want_ds as u8, (want_ds >> 8) as u8, // mov ax, want_ds
        0x8e, 0xd8, // mov ds, ax
        0x66, 0xb8, want_es as u8, (want_es >> 8) as u8, // mov ax, want_es
        0x8e, 0xc0, // mov es, ax
        0xb8, 0x27, 0x00, 0x00, 0x00, // mov eax, 39
        0x0f, 0x05, // syscall #1
        0xc6, 0x07, 0x42, // mov byte ptr [rdi], 0x42 -> #PF(WRITE)
        0x31, 0xc0, // xor eax, eax
        0x66, 0x8c, 0xd8, // mov ax, ds
        0x49, 0x89, 0xc4, // mov r12, rax
        0x31, 0xc0, // xor eax, eax
        0x66, 0x8c, 0xc0, // mov ax, es
        0x49, 0x89, 0xc5, // mov r13, rax
        0xb8, 0x3c, 0x00, 0x00, 0x00, // mov eax, 60
        0x0f, 0x05, // syscall #2
    ];
    write_bytes(backing.base, 0, &code);

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let code_va = 0x0040_0000u64;
    let stack_va = 0x0060_0000u64;
    let fault_va = 0x0070_0000u64;
    let tls_va = 0x0080_0000u64;

    kvm.map(
        space,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    kvm.map(
        space,
        GuestRange::new(stack_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: PAGE_SIZE,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack");

    let mut regs = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE - 8);
    regs.ds = if want_ds == USER_DS as u16 {
        0
    } else {
        USER_DS
    };
    regs.es = if want_es == USER_DS as u16 {
        0
    } else {
        USER_DS
    };
    regs.rdi = fault_va;

    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("syscall #1"),
        Exit::Syscall
    );
    assert_eq!(regs.ds, u64::from(want_ds), "ds on syscall #1");
    assert_eq!(regs.es, u64::from(want_es), "es on syscall #1");

    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("#PF"),
        Exit::Fault {
            addr: fault_va,
            access: Access::WRITE,
        }
    );
    assert_eq!(regs.ds, u64::from(want_ds), "ds on #PF exit");
    assert_eq!(regs.es, u64::from(want_es), "es on #PF exit");

    // Demand-map faulting page and change fs_base to force a full sregs reload.
    kvm.map(
        space,
        GuestRange::new(fault_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: 2 * PAGE_SIZE,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map fault page");
    regs.fs_base = tls_va;

    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("syscall #2"),
        Exit::Syscall
    );
    assert_eq!(
        regs.ds,
        u64::from(want_ds),
        "ds on syscall #2 after sregs reload"
    );
    assert_eq!(
        regs.es,
        u64::from(want_es),
        "es on syscall #2 after sregs reload"
    );
    assert_eq!(
        regs.r12,
        u64::from(want_ds),
        "guest `mov ax, ds` after sregs reload"
    );
    assert_eq!(
        regs.r13,
        u64::from(want_es),
        "guest `mov ax, es` after sregs reload"
    );

    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space).expect("destroy space");
    host.release_region(backing.id).expect("release backing");
}

#[test]
fn kvm_x86_64_ring3_ds_es_readback_and_reload_persistence() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let host = LinuxHost::new();
    // GDT index 5 (DPL 3 data): Ring-3 load succeeds for RPL 0..=3 (max(CPL, RPL) <= DPL) and preserves RPL.
    run_ds_es_case(&kvm, &host, 0, USER_CS as u16);
    run_ds_es_case(&kvm, &host, USER32_CS as u16, 0);
    run_ds_es_case(&kvm, &host, USER_DS as u16, 0x28);
    run_ds_es_case(&kvm, &host, 0x29, 0x2a);

    let kvm_no_sync = KvmPlatform::with_registry_without_sync_regs(host.registry())
        .expect("KvmPlatform::with_registry_without_sync_regs");
    assert!(!kvm_no_sync.has_sync_regs());
    run_ds_es_case(&kvm_no_sync, &host, 0, USER_CS as u16);
    run_ds_es_case(&kvm_no_sync, &host, USER32_CS as u16, 0);
    run_ds_es_case(&kvm_no_sync, &host, USER_DS as u16, 0x28);
    run_ds_es_case(&kvm_no_sync, &host, 0x29, 0x2a);
}

fn run_selector_sanitization_and_updates(kvm: &KvmPlatform, host: &LinuxHost) {
    let backing = host.alloc_backing(4 * PAGE).expect("alloc backing");
    let fs_sentinel = 0xfeed_face_cafe_beefu64;
    let gs_sentinel = 0x1234_5678_9abc_def0u64;
    write_u64(backing.base, PAGE, fs_sentinel);
    write_u64(backing.base, 2 * PAGE, gs_sentinel);

    // Code A (at code_va): read ds -> r12, es -> r13, fs -> r14, gs -> r15; syscall #1.
    #[rustfmt::skip]
    let read_segs_code: [u8; 43] = [
        0x31, 0xc0, 0x66, 0x8c, 0xd8, 0x49, 0x89, 0xc4, // xor eax,eax; mov ax,ds; mov r12,rax
        0x31, 0xc0, 0x66, 0x8c, 0xc0, 0x49, 0x89, 0xc5, // xor eax,eax; mov ax,es; mov r13,rax
        0x31, 0xc0, 0x66, 0x8c, 0xe0, 0x49, 0x89, 0xc6, // xor eax,eax; mov ax,fs; mov r14,rax
        0x31, 0xc0, 0x66, 0x8c, 0xe8, 0x49, 0x89, 0xc7, // xor eax,eax; mov ax,gs; mov r15,rax
        0xb8, 0x27, 0x00, 0x00, 0x00, // mov eax, 39
        0x0f, 0x05, // syscall
        0x90, 0x90, 0x90, 0x90,
    ];
    write_bytes(backing.base, 0, &read_segs_code);

    let space = kvm.new_address_space().expect("new_address_space");
    let vcpu = kvm.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let code_va = 0x0040_0000u64;
    let tls_fs_va = 0x0050_0000u64;
    let tls_gs_va = 0x0051_0000u64;
    let stack_va = 0x0060_0000u64;

    for (i, (va, prot)) in [
        (code_va, Prot::READ.union(Prot::EXEC)),
        (tls_fs_va, Prot::READ.union(Prot::WRITE)),
        (tls_gs_va, Prot::READ.union(Prot::WRITE)),
        (stack_va, Prot::READ.union(Prot::WRITE)),
    ]
    .into_iter()
    .enumerate()
    {
        kvm.map(
            space,
            GuestRange::new(va, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: backing.id,
                offset: (i as u64) * PAGE_SIZE,
                len: PAGE_SIZE,
            }),
            prot,
        )
        .expect("map");
    }

    let base_regs = {
        let mut r = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE - 8);
        X86_64::set_tls(&mut r, tls_fs_va);
        r.gs_base = tls_gs_va;
        r.ds = USER_CS;
        r.es = USER32_CS;
        r
    };

    // GDT index 5 (DPL 3 data): Ring-3 load succeeds for RPL 0..=3 (max(CPL, RPL) <= DPL) and preserves RPL.
    for &sel in &[0x28u64, 0x29, 0x2a, USER_DS] {
        for field in 0..4 {
            let mut r = base_regs;
            match field {
                0 => r.ds = sel,
                1 => r.es = sel,
                2 => r.fs = sel,
                _ => r.gs = sel,
            }
            assert_eq!(
                kvm.run(vcpu, space, &mut r)
                    .expect("valid index-5 selector must survive load"),
                Exit::Syscall,
                "valid selector {sel:#x} in field {field}"
            );
            let want_ds = if field == 0 { sel } else { USER_CS };
            let want_es = if field == 1 { sel } else { USER32_CS };
            let want_fs = if field == 2 { sel } else { 0 };
            let want_gs = if field == 3 { sel } else { 0 };
            assert_eq!(r.ds, want_ds, "valid {sel:#x} field {field}: regs.ds");
            assert_eq!(r.es, want_es, "valid {sel:#x} field {field}: regs.es");
            assert_eq!(r.fs, want_fs, "valid {sel:#x} field {field}: regs.fs");
            assert_eq!(r.gs, want_gs, "valid {sel:#x} field {field}: regs.gs");
            assert_eq!(r.r12, want_ds, "valid {sel:#x} field {field}: guest ds");
            assert_eq!(r.r13, want_es, "valid {sel:#x} field {field}: guest es");
            assert_eq!(r.r14, want_fs, "valid {sel:#x} field {field}: guest fs");
            assert_eq!(r.r15, want_gs, "valid {sel:#x} field {field}: guest gs");
            assert_eq!(
                r.fs_base, tls_fs_va,
                "valid {sel:#x} field {field}: regs.fs_base"
            );
            assert_eq!(
                r.gs_base, tls_gs_va,
                "valid {sel:#x} field {field}: regs.gs_base"
            );
        }
    }

    // Selectors Ring 3 could not load must fall back to null (selector 0, base 0),
    // matching Linux `loadsegment` `#GP` fixup, without returning an error.
    let bad_selectors: &[u64] = &[
        0x04,       // LDT (TI=1)
        0x08,       // KERNEL_CS (DPL=0)
        0x0b,       // KERNEL_CS with RPL=3 (DPL=0)
        0x10,       // KERNEL_DS (DPL=0)
        0x13,       // KERNEL_DS with RPL=3 (DPL=0)
        0x18,       // Unused not-present entry
        0x38,       // TSS (S=0)
        0x3b,       // TSS with RPL=3 (S=0)
        0x48,       // Past GDT limit
        0x0100,     // Out of range
        1u64 << 16, // Non-zero upper bits
        u64::MAX,
    ];
    for &bad in bad_selectors {
        for field in 0..4 {
            let mut r = base_regs;
            match field {
                0 => r.ds = bad,
                1 => r.es = bad,
                2 => r.fs = bad,
                _ => r.gs = bad,
            }
            assert_eq!(
                kvm.run(vcpu, space, &mut r)
                    .expect("bad selector must sanitize rather than error"),
                Exit::Syscall,
                "bad selector {bad:#x} in field {field}"
            );
            let want_ds = if field == 0 { 0 } else { USER_CS };
            let want_es = if field == 1 { 0 } else { USER32_CS };
            let want_fs_base = if field == 2 { 0 } else { tls_fs_va };
            let want_gs_base = if field == 3 { 0 } else { tls_gs_va };
            assert_eq!(r.ds, want_ds, "bad {bad:#x} field {field}: regs.ds");
            assert_eq!(r.es, want_es, "bad {bad:#x} field {field}: regs.es");
            assert_eq!(r.fs, 0, "bad {bad:#x} field {field}: regs.fs");
            assert_eq!(r.gs, 0, "bad {bad:#x} field {field}: regs.gs");
            assert_eq!(r.r12, want_ds, "bad {bad:#x} field {field}: guest ds");
            assert_eq!(r.r13, want_es, "bad {bad:#x} field {field}: guest es");
            assert_eq!(r.r14, 0, "bad {bad:#x} field {field}: guest fs");
            assert_eq!(r.r15, 0, "bad {bad:#x} field {field}: guest gs");
            assert_eq!(
                r.fs_base, want_fs_base,
                "bad {bad:#x} field {field}: regs.fs_base"
            );
            assert_eq!(
                r.gs_base, want_gs_base,
                "bad {bad:#x} field {field}: regs.gs_base"
            );
        }
    }

    // Valid run after sanitization: guest zeroes fs (clearing FS.base), then caller restores
    // the original `tls_fs_va` (cache must notice hardware diverged) and updates ds/es.
    #[rustfmt::skip]
    let update_code: [u8; 56] = [
        0x31, 0xc0, // xor eax, eax
        0x8e, 0xe0, // mov fs, ax (null: clears FS.base on Intel)
        0xb8, 0x27, 0x00, 0x00, 0x00, // mov eax, 39
        0x0f, 0x05, // syscall #1
        0x31, 0xc0, 0x66, 0x8c, 0xd8, 0x49, 0x89, 0xc4, // ds -> r12
        0x31, 0xc0, 0x66, 0x8c, 0xc0, 0x49, 0x89, 0xc5, // es -> r13
        0x64, 0x4c, 0x8b, 0x34, 0x25, 0x00, 0x00, 0x00, 0x00, // mov r14, fs:[0]
        0x65, 0x4c, 0x8b, 0x3c, 0x25, 0x00, 0x00, 0x00, 0x00, // mov r15, gs:[0]
        0xb8, 0x3c, 0x00, 0x00, 0x00, // mov eax, 60
        0x0f, 0x05, // syscall #2
        0x90, 0x90, 0x90, 0x90,
    ];
    write_bytes(backing.base, 0, &update_code);

    let mut regs = base_regs;
    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("syscall #1"),
        Exit::Syscall
    );
    regs.fs_base = tls_fs_va;
    regs.ds = USER_CS;
    regs.es = USER32_CS;

    assert_eq!(
        kvm.run(vcpu, space, &mut regs).expect("syscall #2"),
        Exit::Syscall
    );
    assert_eq!(regs.r12, USER_CS, "guest must see caller-updated ds");
    assert_eq!(regs.r13, USER32_CS, "guest must see caller-updated es");
    assert_eq!(
        regs.r14, fs_sentinel,
        "guest must see reloaded fs_base after null mov"
    );
    assert_eq!(regs.r15, gs_sentinel, "guest must see preserved gs_base");
    assert_eq!(regs.ds, USER_CS);
    assert_eq!(regs.es, USER32_CS);
    assert_eq!(regs.fs_base, tls_fs_va);
    assert_eq!(regs.gs_base, tls_gs_va);

    kvm.destroy_vcpu(vcpu).expect("destroy_vcpu");
    kvm.destroy_address_space(space).expect("destroy space");
    host.release_region(backing.id).expect("release backing");
}

#[test]
fn kvm_x86_64_segment_selector_validation_and_caller_updates() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    let host = LinuxHost::new();
    run_selector_sanitization_and_updates(&kvm, &host);

    let kvm_no_sync = KvmPlatform::with_registry_without_sync_regs(host.registry())
        .expect("KvmPlatform::with_registry_without_sync_regs");
    assert!(!kvm_no_sync.has_sync_regs());
    run_selector_sanitization_and_updates(&kvm_no_sync, &host);
}

// ---------------------------------------------------------------------------
// Platform::reset_vcpu acceptance tests (x86-64 KVM)
// ---------------------------------------------------------------------------
