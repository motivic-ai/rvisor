use crate::harness::*;

#[test]
fn x86_64_ptrace_map_protect_unmap_and_readonly_file_backings() {
    let host = LinuxHost::new();
    let plat = PtracePlatform::new().expect("PtracePlatform::new");
    let dyn_plat: &dyn Platform = &plat;

    let space = dyn_plat.new_address_space().expect("new_address_space");
    let vcpu = dyn_plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    let code_reg = host.alloc_backing(PAGE).expect("alloc code");
    let data_reg = host.alloc_backing(PAGE).expect("alloc data");

    // +0x00: movq %rsi, (%rdi); syscall   (write + trap)
    // +0x10: movq (%rdi), %rax; syscall   (read + trap)
    write_host_bytes(code_reg.base, 0x00, &[0x48, 0x89, 0x37, 0x0f, 0x05]);
    write_host_bytes(code_reg.base, 0x10, &[0x48, 0x8b, 0x07, 0x0f, 0x05]);

    let code_addr = 0x0000_0000_0040_0000u64;
    let data_addr = 0x0000_0000_0050_0000u64;

    map_page(
        dyn_plat,
        space,
        code_reg.id,
        code_addr,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    map_page(
        dyn_plat,
        space,
        data_reg.id,
        data_addr,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map data RW");

    // 1. Guest writes value to RW page -> host backing observes it immediately.
    let magic = 0x1337_C0DE_ABCD_9876u64;
    let mut regs = X86_64::init_user_regs(code_addr, 0x0000_0000_0060_0000);
    regs.rdi = data_addr + 0x40;
    regs.rsi = magic;
    regs.rax = syscall::SYS_GETPID;
    assert_eq!(dyn_plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    let observed = read_host_bytes(data_reg.base, 0x40, 8);
    assert_eq!(u64::from_le_bytes(observed.try_into().unwrap()), magic);

    // 2. Protect page to READ -> guest read succeeds, guest write faults immediately.
    dyn_plat
        .protect(space, GuestRange::new(data_addr, PAGE_SIZE), Prot::READ)
        .expect("protect READ");

    regs.rip = code_addr + 0x10;
    regs.rax = 0;
    assert_eq!(dyn_plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(
        regs.orig_rax, magic,
        "guest read must see previously written bytes"
    );

    regs.rip = code_addr;
    regs.rsi = 0x9999;
    assert_eq!(
        dyn_plat.run(vcpu, space, &mut regs),
        Ok(Exit::Fault {
            addr: data_addr + 0x40,
            access: Access::UNKNOWN,
        })
    );

    // 3. Unmap page -> guest read faults immediately.
    dyn_plat
        .unmap(space, GuestRange::new(data_addr, PAGE_SIZE))
        .expect("unmap data");
    regs.rip = code_addr + 0x10;
    assert_eq!(
        dyn_plat.run(vcpu, space, &mut regs),
        Ok(Exit::Fault {
            addr: data_addr + 0x40,
            access: Access::UNKNOWN,
        })
    );

    // 4. Read-only file source & map_readonly_private backings map via `MAP_PRIVATE | MAP_FIXED`
    //    (matching `resolve_map_source` and `arm64::PtracePlatform`), respecting `file_offset`
    //    and allowing private CoW writes in the stub without modifying the underlying file on disk.
    let tmp = temp_dir();
    let ro_path = tmp.path().join("ro.bin");
    {
        let mut f = File::create(&ro_path).expect("create ro file");
        let mut buf = vec![0u8; 2 * PAGE];
        buf[0..8].copy_from_slice(&0xAAAA_BBBB_CCCC_DDDDu64.to_le_bytes());
        buf[PAGE..PAGE + 8].copy_from_slice(&0x1111_2222_3333_4444u64.to_le_bytes());
        f.write_all(&buf).expect("write ro file");
        f.sync_all().expect("sync ro file");
    }
    let ro_source_id = host
        .register_readonly_file(File::open(&ro_path).expect("open ro file"))
        .expect("register_readonly_file");
    let ro_priv = host
        .map_readonly_private(ro_source_id, PAGE_SIZE, PAGE)
        .expect("map_readonly_private at offset 1 page");

    // Map ro_priv (file_offset = 4096) RW (MAP_PRIVATE): guest reads page 1, writes privately,
    // observes its own private CoW write, while the underlying file on disk stays untouched.
    map_page(
        dyn_plat,
        space,
        ro_priv.id,
        data_addr,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map ro_priv RW (MAP_PRIVATE)");
    regs.rip = code_addr + 0x10;
    regs.rdi = data_addr;
    assert_eq!(dyn_plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(regs.orig_rax, 0x1111_2222_3333_4444u64);

    let cow_val1 = 0xFEED_FACE_CAFE_BEEFu64;
    regs.rip = code_addr;
    regs.rdi = data_addr;
    regs.rsi = cow_val1;
    assert_eq!(dyn_plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));

    regs.rip = code_addr + 0x10;
    regs.rdi = data_addr;
    assert_eq!(dyn_plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(
        regs.orig_rax, cow_val1,
        "guest must observe its own private CoW write"
    );

    // Map raw ro_source_id at run.offset = 0 RW (MAP_PRIVATE): guest reads page 0, writes
    // privately, and observes its own private CoW write without mutating the file on disk.
    map_page(
        dyn_plat,
        space,
        RegionId(ro_source_id),
        data_addr,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map ro_source RW (MAP_PRIVATE)");
    regs.rip = code_addr + 0x10;
    regs.rdi = data_addr;
    assert_eq!(dyn_plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(regs.orig_rax, 0xAAAA_BBBB_CCCC_DDDDu64);

    let cow_val0 = 0x1234_5678_9ABC_DEF0u64;
    regs.rip = code_addr;
    regs.rdi = data_addr;
    regs.rsi = cow_val0;
    assert_eq!(dyn_plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));

    regs.rip = code_addr + 0x10;
    regs.rdi = data_addr;
    assert_eq!(dyn_plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(
        regs.orig_rax, cow_val0,
        "guest must observe its own private CoW write on raw ro_source"
    );

    // Verify underlying file on disk was NEVER modified by either guest private write.
    let on_disk = fs::read(&ro_path).expect("re-read ro file");
    assert_eq!(
        u64::from_le_bytes(on_disk[0..8].try_into().unwrap()),
        0xAAAA_BBBB_CCCC_DDDDu64,
        "underlying read-only file page 0 must never be mutated by guest writes"
    );
    assert_eq!(
        u64::from_le_bytes(on_disk[PAGE..PAGE + 8].try_into().unwrap()),
        0x1111_2222_3333_4444u64,
        "underlying read-only file page 1 must never be mutated by guest writes"
    );

    // Verify RO protection on PrivateFile still rejects guest writes.
    map_page(
        dyn_plat,
        space,
        RegionId(ro_source_id),
        data_addr,
        Prot::READ,
    )
    .expect("map ro_source RO");
    regs.rip = code_addr;
    regs.rdi = data_addr;
    regs.rsi = 0x5555;
    assert_eq!(
        dyn_plat.run(vcpu, space, &mut regs),
        Ok(Exit::Fault {
            addr: data_addr,
            access: Access::UNKNOWN,
        })
    );

    dyn_plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    dyn_plat
        .destroy_address_space(space)
        .expect("destroy_address_space");
}

#[test]
fn x86_64_ptrace_enforces_rule_h2_layout_and_executes_sigreturn_trampoline() {
    let host = LinuxHost::new();
    let plat = PtracePlatform::new().expect("PtracePlatform::new");
    let dyn_plat: &dyn Platform = &plat;

    // Capabilities & layout checks.
    let caps = dyn_plat.caps();
    assert_eq!(caps.arch, ArchKind::X86_64);
    assert!(!caps.cpu_feature_masking);
    assert!(!caps.native_dirty_tracking);
    assert!(!caps.precise_fault_access);
    assert!(caps.device_mapping);
    // The host's XSAVE layout (FXSAVE without XSAVE); checked in detail in xsave_fp_state.rs.
    assert!(
        caps.fp_state == FXSAVE_FP_LAYOUT
            || (caps.fp_state.align == 64 && caps.fp_state.size >= 576)
    );
    assert_eq!(dyn_plat.layout(), X86_64_LAYOUT);
    assert_eq!(
        dyn_plat.set_dirty_tracking(true),
        Err(PlatformError::Unsupported)
    );
    assert_eq!(dyn_plat.take_dirty(), None);

    // Unknown IDs return InvalidArgument.
    assert_eq!(
        dyn_plat.destroy_address_space(SpaceId(0)),
        Err(PlatformError::InvalidArgument)
    );
    assert_eq!(
        dyn_plat.destroy_vcpu(VcpuId(0)),
        Err(PlatformError::InvalidArgument)
    );
    assert_eq!(
        dyn_plat.kick(VcpuId(999_999)),
        Err(PlatformError::InvalidArgument)
    );

    let space = dyn_plat.new_address_space().expect("new_address_space");
    let vcpu = dyn_plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    // Verify Rule H2 stub isolation and W^X directly in `/proc/<stub_pid>/maps`:
    // ZERO mappings below `X86_64_LAYOUT.stub_reserved.start`, all user mappings
    // strictly inside `X86_64_LAYOUT.stub_reserved` (excluding kernel `[vsyscall]`),
    // and NO stub VMA is simultaneously writable and executable.
    let stub_pid = plat.stub_pid(space).expect("live stub pid");
    let maps = fs::read_to_string(format!("/proc/{stub_pid}/maps")).expect("read stub maps");
    let mut stub_vma_count = 0usize;
    for line in maps.lines() {
        let mut fields = line.split_whitespace();
        let range = fields.next().expect("range field");
        let perms = fields.next().expect("perms field");
        let (start_s, end_s) = range.split_once('-').expect("start-end");
        let start = u64::from_str_radix(start_s, 16).expect("parse start");
        let end = u64::from_str_radix(end_s, 16).expect("parse end");
        // Skip kernel-space [vsyscall] page (>= 0xffff_...).
        if start >= 0x0000_8000_0000_0000 {
            continue;
        }
        assert!(
            start >= X86_64_LAYOUT.stub_reserved.start && end <= X86_64_LAYOUT.stub_reserved.end,
            "stub VMA [{start:#x}, {end:#x}) escaped stub_reserved ({:?}): {line}",
            X86_64_LAYOUT.stub_reserved
        );
        assert!(
            !(perms.contains('w') && perms.contains('x')),
            "stub VMA [{start:#x}, {end:#x}) violates W^X ({perms}): {line}"
        );
        stub_vma_count += 1;
    }
    assert!(stub_vma_count >= 1, "expected at least one stub VMA");

    let backing = host.alloc_backing(PAGE).expect("alloc shareable backing");
    let private_anon = host.alloc_region(PAGE).expect("alloc private anon");

    // Reject private Host::alloc_region in Platform::map.
    assert_eq!(
        map_page(
            dyn_plat,
            space,
            private_anon.id,
            0x0000_0000_0040_0000,
            Prot::READ
        ),
        Err(PlatformError::InvalidArgument)
    );

    // Reject MapSource::Device naming a device that was never registered.
    assert_eq!(
        dyn_plat.map(
            space,
            GuestRange::new(0x0000_0000_0040_0000, PAGE_SIZE),
            MapSource::Device(DeviceRange {
                device_id: 0,
                offset: 0,
                len: PAGE_SIZE,
                cache_mode: CacheMode::Uncached,
            }),
            Prot::READ,
        ),
        Err(PlatformError::InvalidArgument)
    );

    // Reject out-of-bounds ExtentRun and mismatched run.len != at.len.
    assert_eq!(
        dyn_plat.map(
            space,
            GuestRange::new(0x0000_0000_0040_0000, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: backing.id,
                offset: PAGE_SIZE,
                len: PAGE_SIZE,
            }),
            Prot::READ,
        ),
        Err(PlatformError::InvalidArgument)
    );
    assert_eq!(
        dyn_plat.map(
            space,
            GuestRange::new(0x0000_0000_0040_0000, 2 * PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: backing.id,
                offset: 0,
                len: PAGE_SIZE,
            }),
            Prot::READ,
        ),
        Err(PlatformError::InvalidArgument)
    );

    // Reject zero-length range with InvalidArgument (matching shared validate_guest_range).
    let zero_range = GuestRange::new(0x0000_0000_0040_0000, 0);
    assert_eq!(
        dyn_plat.map(
            space,
            zero_range,
            MapSource::Extents(ExtentRun {
                region: backing.id,
                offset: 0,
                len: 0,
            }),
            Prot::READ,
        ),
        Err(PlatformError::InvalidArgument)
    );
    assert_eq!(
        dyn_plat.protect(space, zero_range, Prot::READ),
        Err(PlatformError::InvalidArgument)
    );
    assert_eq!(
        dyn_plat.unmap(space, zero_range),
        Err(PlatformError::InvalidArgument)
    );

    // Reject low_reserved, stub_reserved, non-trampoline vdso_reserved, unaligned, overflow.
    let invalid_ranges = [
        GuestRange::new(0, PAGE_SIZE),
        GuestRange::new(X86_64_LAYOUT.low_reserved.end - PAGE_SIZE, 2 * PAGE_SIZE),
        GuestRange::new(X86_64_LAYOUT.stub_reserved.start, PAGE_SIZE),
        GuestRange::new(X86_64_LAYOUT.stub_reserved.start + 0x10_0000, PAGE_SIZE),
        GuestRange::new(
            X86_64_LAYOUT.sigreturn_trampoline_page + PAGE_SIZE,
            PAGE_SIZE,
        ),
        GuestRange::new(X86_64_LAYOUT.sigreturn_trampoline_page, 2 * PAGE_SIZE),
        GuestRange::new(0x0000_0000_0040_0001, PAGE_SIZE),
        GuestRange::new(u64::MAX - PAGE_SIZE + 1, 2 * PAGE_SIZE),
    ];
    for range in invalid_ranges {
        assert_eq!(
            dyn_plat.map(
                space,
                range,
                MapSource::Extents(ExtentRun {
                    region: backing.id,
                    offset: 0,
                    len: range.len,
                }),
                Prot::READ,
            ),
            Err(PlatformError::InvalidAddress),
            "map must reject invalid range {range:?}"
        );
        assert_eq!(
            dyn_plat.protect(space, range, Prot::READ),
            Err(PlatformError::InvalidAddress),
            "protect must reject invalid range {range:?}"
        );
        assert_eq!(
            dyn_plat.unmap(space, range),
            Err(PlatformError::InvalidAddress),
            "unmap must reject invalid range {range:?}"
        );
    }

    // Permit X86_64_LAYOUT.sigreturn_trampoline_page mapped RX and execute SIGRETURN_TRAMPOLINE.
    write_host_bytes(backing.base, 0, SIGRETURN_TRAMPOLINE);
    map_page(
        dyn_plat,
        space,
        backing.id,
        X86_64_LAYOUT.sigreturn_trampoline_page,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map sigreturn trampoline page RX");

    let mut regs = X86_64::init_user_regs(
        X86_64_LAYOUT.sigreturn_trampoline_addr,
        0x0000_0000_0050_0000,
    );
    assert_eq!(dyn_plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(X86_64::syscall_nr(&regs), syscall::SYS_RT_SIGRETURN);
    assert_eq!(regs.rax, syscall::SYS_RT_SIGRETURN);
    assert_eq!(
        regs.rip,
        X86_64_LAYOUT.sigreturn_trampoline_addr + SIGRETURN_TRAMPOLINE.len() as u64
    );

    dyn_plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    dyn_plat
        .destroy_address_space(space)
        .expect("destroy_address_space");
}
