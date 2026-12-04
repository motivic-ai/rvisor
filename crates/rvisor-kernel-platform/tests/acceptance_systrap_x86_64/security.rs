use crate::harness::*;

/// Regression test 4 (B1 + split vCPU seccomp filter):
/// Verifies both defense-in-depth layers on stub mappings:
/// 1. `/proc/{pid}/smaps` shows `VM_MAYWRITE` (`mw`) is absent from both sealed
///    `stub_code` (`F_SEAL_WRITE`) and RO `MmReqPage` (`O_RDONLY` fd), and both
///    stub threads run under `Seccomp: 2`.
/// 2. If a malicious guest locates a `syscall; ret` gadget inside the vCPU runtime
///    window and invokes `SYS_MPROTECT(..., RWX)`, the dedicated vCPU seccomp
///    filter kills the entire stub process immediately (`SECCOMP_RET_KILL_PROCESS`
///    -> warden observes `ESRCH`) before `sys_mprotect` can even execute.
#[test]
fn systrap_x86_64_sealed_code_memfd_blocks_mprotect_rwx() {
    let host = LinuxHost::new();
    let plat = SeccompTrapPlatform::new().expect("create SeccompTrapPlatform");
    let space = plat.new_address_space().expect("new_address_space");
    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    let stub_pid = plat.stub_pid(space).expect("stub_pid");
    let maps = fs::read_to_string(format!("/proc/{stub_pid}/maps")).expect("read stub maps");
    let (stub_code_base, stub_code_len) = maps
        .lines()
        .find_map(|line| {
            let mut parts = line.split_whitespace();
            let range = parts.next()?;
            let perms = parts.next()?;
            if perms != "r-xs" {
                return None;
            }
            let (lo_hex, hi_hex) = range.split_once('-')?;
            let lo = u64::from_str_radix(lo_hex, 16).ok()?;
            let hi = u64::from_str_radix(hi_hex, 16).ok()?;
            if X86_64_LAYOUT.stub_reserved.contains(lo) {
                Some((lo, hi - lo))
            } else {
                None
            }
        })
        .expect("locate stub r-xs sealed code mapping in /proc/{pid}/maps");

    let mem = host
        .alloc_backing(2 * PAGE_SIZE as usize)
        .expect("alloc_backing");
    let code_va = 0x00c0_0000u64;
    let stack_va = 0x00c1_0000u64;

    // Malicious guest payload:
    // Inputs: r8 = stub_code_base, r9 = stub_code_len
    // Scans [r8 .. r8 + r9 - 3) for `0f 05 c3` (`syscall; ret`), then invokes:
    //   rax = 10 (SYS_MPROTECT), rdi = stub_code_base, rsi = stub_code_len, rdx = 7 (RWX)
    //   call gadget
    // Stores gadget address in r12 (non-zero if found) and syscall result in rbx, then traps.
    //
    // Disassembly:
    //   00: mov r10, r8              (4d 89 c2)
    //   03: lea r11, [r8 + r9 - 3]   (4f 8d 5c 08 fd)
    // loop (08):
    //   08: cmp r10, r11             (4d 39 da)
    //   0b: jae not_found (+0x34)    (73 34) -> 0x41
    //   0d: cmp byte ptr [r10], 0x0f     (41 80 3a 0f)
    //   11: jne next (+0x10)         (75 10) -> 0x23
    //   13: cmp byte ptr [r10+1], 0x05   (41 80 7a 01 05)
    //   18: jne next (+0x09)         (75 09) -> 0x23
    //   1a: cmp byte ptr [r10+2], 0xc3   (41 80 7a 02 c3)
    //   1f: je found (+0x07)         (74 07) -> 0x28
    // next (21..27 -> actually starts at 21? Wait: 1f + 2 = 21! Adjust offsets carefully!)
    // Let's count exact bytes:
    //   00..03: 4d 89 c2              mov r10, r8
    //   03..08: 4f 8d 5c 08 fd        lea r11, [r8 + r9 - 3]
    //   08..0b: 4d 39 da              cmp r10, r11
    //   0b..0d: 73 32                 jae not_found (0x0d + 0x32 = 0x3f)
    //   0d..11: 41 80 3a 0f           cmp byte ptr [r10], 0x0f
    //   11..13: 75 0e                 jne next (0x13 + 0x0e = 0x21)
    //   13..18: 41 80 7a 01 05        cmp byte ptr [r10+1], 0x05
    //   18..1a: 75 07                 jne next (0x1a + 0x07 = 0x21)
    //   1a..1f: 41 80 7a 02 c3        cmp byte ptr [r10+2], 0xc3
    //   1f..21: 74 05                 je found (0x21 + 0x05 = 0x26)
    // next (21):
    //   21..24: 49 ff c2              inc r10
    //   24..26: eb e2                 jmp loop (0x26 - 0x1e = 0x08)
    // found (26):
    //   26..29: 4d 89 d4              mov r12, r10
    //   29..2c: 4c 89 c7              mov rdi, r8
    //   2c..2f: 4c 89 ce              mov rsi, r9
    //   2f..34: ba 07 00 00 00        mov edx, 7        ; PROT_READ|PROT_WRITE|PROT_EXEC
    //   34..39: b8 0a 00 00 00        mov eax, 10       ; SYS_MPROTECT
    //   39..3c: 41 ff d2              call r10          ; invoke stub `syscall; ret` gadget
    //   3c..3f: 48 89 c3              mov rbx, rax
    // not_found (3f):
    //   3f..44: b8 27 00 00 00        mov eax, 39       ; SYS_GETPID
    //   44..46: 0f 05                 syscall
    #[rustfmt::skip]
    let guest_exploit: &[u8] = &[
        0x4d, 0x89, 0xc2,
        0x4f, 0x8d, 0x5c, 0x08, 0xfd,
        0x4d, 0x39, 0xda,
        0x73, 0x32,
        0x41, 0x80, 0x3a, 0x0f,
        0x75, 0x0e,
        0x41, 0x80, 0x7a, 0x01, 0x05,
        0x75, 0x07,
        0x41, 0x80, 0x7a, 0x02, 0xc3,
        0x74, 0x05,
        0x49, 0xff, 0xc2,
        0xeb, 0xe2,
        0x4d, 0x89, 0xd4,
        0x4c, 0x89, 0xc7,
        0x4c, 0x89, 0xce,
        0xba, 0x07, 0x00, 0x00, 0x00,
        0xb8, 0x0a, 0x00, 0x00, 0x00,
        0x41, 0xff, 0xd2,
        0x48, 0x89, 0xc3,
        0xb8, 0x27, 0x00, 0x00, 0x00,
        0x0f, 0x05,
    ];
    write_region_bytes(mem.base, 0, guest_exploit);
    map_backing(
        &plat,
        space,
        code_va,
        mem.id,
        0,
        PAGE_SIZE,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    map_backing(
        &plat,
        space,
        stack_va,
        mem.id,
        PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack");

    let mut regs = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    regs.r8 = stub_code_base;
    regs.r9 = stub_code_len;
    regs.r12 = 0;
    regs.rbx = 0;

    // 1. Verify kernel-level VMA hardening in `/proc/{stub_pid}/smaps` and `/proc/{stub_pid}/status`:
    //    - Both threads (MM + vCPU) run with `Seccomp: 2` (filter mode).
    //    - Neither the sealed `stub_code` VMA (`F_SEAL_WRITE`) nor the RO `MmReqPage` VMA
    //      (`O_RDONLY` fd) has `mw` (`VM_MAYWRITE`), so Linux refuses `mprotect(..., PROT_WRITE)`.
    let layout = plat.debug_stub_layout(space).expect("debug_stub_layout");
    let status = fs::read_to_string(format!("/proc/{stub_pid}/status")).expect("read stub status");
    assert!(
        status.lines().any(|l| l.trim() == "Threads:\t2"),
        "expected 2 stub threads (MM + vCPU), got:\n{status}"
    );
    let mut task_seccomp_count = 0usize;
    for entry in fs::read_dir(format!("/proc/{stub_pid}/task")).expect("read stub tasks") {
        let tid = entry.expect("task entry").file_name();
        let tstatus = fs::read_to_string(format!(
            "/proc/{stub_pid}/task/{}/status",
            tid.to_string_lossy()
        ))
        .expect("read task status");
        assert!(
            tstatus.lines().any(|l| l.trim() == "Seccomp:\t2"),
            "every stub thread must run under Seccomp filter mode (2), tid={}:\n{tstatus}",
            tid.to_string_lossy()
        );
        task_seccomp_count += 1;
    }
    assert_eq!(task_seccomp_count, 2);

    let smaps = fs::read_to_string(format!("/proc/{stub_pid}/smaps")).expect("read stub smaps");
    let check_no_maywrite = |start_addr: u64, expected_perms: &str, label: &str| {
        let prefix = format!("{start_addr:x}-");
        let mut lines = smaps.lines();
        let header = lines
            .find(|l| l.starts_with(&prefix))
            .unwrap_or_else(|| panic!("missing {label} VMA at {start_addr:#x} in smaps"));
        let perms = header.split_whitespace().nth(1).unwrap_or("");
        assert_eq!(
            perms, expected_perms,
            "{label} VMA perms mismatch: {header}"
        );
        let vm_flags = lines
            .find(|l| l.starts_with("VmFlags:"))
            .unwrap_or_else(|| panic!("missing VmFlags for {label}"));
        let has_mw = vm_flags.split_whitespace().any(|tok| tok == "mw");
        assert!(
            !has_mw,
            "{label} VMA must NOT carry VM_MAYWRITE (`mw`): {vm_flags}"
        );
    };
    check_no_maywrite(layout.code_start, "r-xs", "sealed stub_code");
    check_no_maywrite(layout.mm_req_addr, "r--s", "RO MmReqPage");

    // 2. Now execute the hostile guest exploit: it locates the `syscall; ret` gadget inside
    //    the vCPU runtime code window and invokes `SYS_MPROTECT(stub_code, len, RWX)`.
    //    The dedicated vCPU seccomp filter MUST kill the stub immediately via
    //    `SECCOMP_RET_KILL_PROCESS` (warden observes `ESRCH`) BEFORE `sys_mprotect` can run.
    assert_eq!(
        plat.run(vcpu, space, &mut regs),
        Err(PlatformError::Backend(Errno::ESRCH.raw())),
        "vCPU seccomp filter must immediately kill stub on SYS_MPROTECT from vCPU gadget"
    );

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(mem.id).expect("release mem");
}

/// Find the address of a `0f 05` (`syscall`) instruction strictly inside `[lo .. hi)`
/// by reading the stub's own RX code mapping via `/proc/{stub_pid}/mem` (or `/proc/self/mem`
/// isn't needed — guest code itself reads `[lo..hi)` directly, or we pass `[lo, hi)` to guest).
///
/// Builds a tiny x86-64 guest payload that scans `[r8 .. r9 - 2)` for `0f 05` (`syscall`),
/// loads `rax = r12` (target syscall number) and `rdi = r13`, `rsi = r14`, `rdx = r15`,
/// and jumps directly to the located `syscall` instruction (`jmp r10`).
fn build_gadget_jump_payload() -> Vec<u8> {
    // Inputs:
    //   r8  = scan start (inclusive)
    //   r9  = scan end (exclusive)
    //   r12 = syscall number to load into rax
    //   r13 = arg0 (rdi)
    //   r14 = arg1 (rsi)
    //   r15 = arg2 (rdx)
    // On gadget found: sets rbx = gadget_addr, loads rax/rdi/rsi/rdx, `jmp r10`.
    // On gadget not found: executes `ud2` (SIGILL) so the test fails loudly!
    //
    // Exact byte offsets:
    //   00..03: 4d 89 c2              mov r10, r8
    //   03..07: 4d 8d 59 fe           lea r11, [r9 - 2]
    // loop (07):
    //   07..0a: 4d 39 da              cmp r10, r11
    //   0a..0c: 73 2b                 jae not_found (0x0c + 0x2b = 0x37)
    //   0c..10: 41 80 3a 0f           cmp byte ptr [r10], 0x0f
    //   10..12: 75 09                 jne next (0x12 + 0x09 = 0x1b)
    //   12..17: 41 80 7a 01 05        cmp byte ptr [r10 + 1], 0x05
    //   17..19: 74 07                 je found (0x19 + 0x07 = 0x20)
    //   19..1b: eb 00                 jmp next (filler)
    // next (1b):
    //   1b..1e: 49 ff c2              inc r10
    //   1e..20: eb e7                 jmp loop (0x20 - 0x19 = 0x07)
    // found (20):
    //   20..23: 4c 89 d3              mov rbx, r10
    //   23..26: 4c 89 e0              mov rax, r12
    //   26..29: 4c 89 ef              mov rdi, r13
    //   29..2c: 4c 89 f6              mov rsi, r14
    //   2c..2f: 4c 89 fa              mov rdx, r15
    //   2f..31: 31 c9                 xor ecx, ecx
    //   31..34: 45 31 c0              xor r8d, r8d
    //   34..37: 41 ff e2              jmp r10
    // not_found (37):
    //   37..39: 0f 0b                 ud2
    vec![
        0x4d, 0x89, 0xc2, // mov r10, r8
        0x4d, 0x8d, 0x59, 0xfe, // lea r11, [r9 - 2]
        0x4d, 0x39, 0xda, // cmp r10, r11
        0x73, 0x2b, // jae not_found (0x37)
        0x41, 0x80, 0x3a, 0x0f, // cmp byte ptr [r10], 0x0f
        0x75, 0x09, // jne next (0x1b)
        0x41, 0x80, 0x7a, 0x01, 0x05, // cmp byte ptr [r10 + 1], 0x05
        0x74, 0x07, // je found (0x20)
        0xeb, 0x00, // jmp next
        0x49, 0xff, 0xc2, // inc r10
        0xeb, 0xe7, // jmp loop (0x07)
        0x4c, 0x89, 0xd3, // mov rbx, r10
        0x4c, 0x89, 0xe0, // mov rax, r12
        0x4c, 0x89, 0xef, // mov rdi, r13
        0x4c, 0x89, 0xf6, // mov rsi, r14
        0x4c, 0x89, 0xfa, // mov rdx, r15
        0x31, 0xc9, // xor ecx, ecx
        0x45, 0x31, 0xc0, // xor r8d, r8d
        0x41, 0xff, 0xe2, // jmp r10
        0x0f, 0x0b, // ud2 (not_found)
    ]
}

#[test]
fn systrap_x86_64_vcpu_seccomp_kills_forbidden_mm_and_fd_syscalls_via_vcpu_gadget() {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat = SeccompTrapPlatform::with_registry(Arc::clone(&registry))
        .expect("create SeccompTrapPlatform");

    let mem = host
        .alloc_backing(2 * PAGE_SIZE as usize)
        .expect("alloc_backing");
    let code_va = 0x00c2_0000u64;
    let stack_va = 0x00c3_0000u64;
    let payload = build_gadget_jump_payload();
    write_region_bytes(mem.base, 0, &payload);

    // Every MM / fd / exec / prctl syscall MUST be killed by the dedicated vCPU seccomp
    // filter when invoked via a `syscall` gadget inside `[vcpu_code_start .. code_end)`.
    let mut forbidden: Vec<(u64, &str)> = vec![
        (9, "SYS_MMAP"),
        (10, "SYS_MPROTECT"),
        (11, "SYS_MUNMAP"),
        (47, "SYS_RECVMSG"),
        (3, "SYS_CLOSE"),
        (157, "SYS_PRCTL"),
        (257, "SYS_OPENAT"),
    ];

    let probe_space = plat.new_address_space().expect("probe space");
    let has_fsgsbase = plat
        .debug_stub_layout(probe_space)
        .expect("layout")
        .has_fsgsbase;
    plat.destroy_address_space(probe_space)
        .expect("destroy probe space");
    if has_fsgsbase {
        forbidden.push((158, "SYS_ARCH_PRCTL (disallowed when FSGSBASE present)"));
    }

    let vcpu = plat
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu");

    for (nr, name) in forbidden {
        let space = plat.new_address_space().expect("new_address_space");
        let layout = plat.debug_stub_layout(space).expect("debug_stub_layout");

        map_backing(
            &plat,
            space,
            code_va,
            mem.id,
            0,
            PAGE_SIZE,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
        map_backing(
            &plat,
            space,
            stack_va,
            mem.id,
            PAGE_SIZE,
            PAGE_SIZE,
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map stack");

        let mut regs = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE);
        regs.r8 = layout.vcpu_code_start;
        regs.r9 = layout.code_end;
        regs.r12 = nr;
        regs.r13 = 0;
        regs.r14 = PAGE_SIZE;
        regs.r15 = 7;

        let res = plat.run(vcpu, space, &mut regs);
        assert_eq!(
            res,
            Err(PlatformError::Backend(Errno::ESRCH.raw())),
            "vCPU seccomp filter MUST kill stub via SECCOMP_RET_KILL_PROCESS on {name} (nr={nr}), got {res:?}"
        );
        plat.destroy_address_space(space)
            .expect("destroy_address_space");
    }

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    host.release_region(mem.id).expect("release mem");
}

#[test]
fn systrap_x86_64_bpf_ip_bounds_trap_bootstrap_and_mm_code_gadgets() {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat = SeccompTrapPlatform::with_registry(Arc::clone(&registry))
        .expect("create SeccompTrapPlatform");

    let space = plat.new_address_space().expect("new_address_space");
    let vcpu = plat
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu");
    let layout = plat.debug_stub_layout(space).expect("debug_stub_layout");

    let mem = host
        .alloc_backing(2 * PAGE_SIZE as usize)
        .expect("alloc_backing");
    let code_va = 0x00c4_0000u64;
    let stack_va = 0x00c5_0000u64;
    let payload = build_gadget_jump_payload();
    write_region_bytes(mem.base, 0, &payload);

    map_backing(
        &plat,
        space,
        code_va,
        mem.id,
        0,
        PAGE_SIZE,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    map_backing(
        &plat,
        space,
        stack_va,
        mem.id,
        PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack");

    // 1. Jumping to a `syscall` gadget in Section 1 (bootstrap code: `[code_start .. mm_code_start)`)
    //    with `rax = SYS_MUNMAP (11)` MUST trap via `SECCOMP_RET_TRAP` (never executed on host!).
    let mut regs = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    regs.r8 = layout.code_start;
    regs.r9 = layout.mm_code_start;
    regs.r12 = 11; // SYS_MUNMAP
    regs.r13 = code_va;
    regs.r14 = PAGE_SIZE;
    assert_eq!(
        plat.run(vcpu, space, &mut regs),
        Ok(Exit::Syscall),
        "bootstrap-section syscall gadget must trap via SECCOMP_RET_TRAP, never execute"
    );
    assert_eq!(X86_64::syscall_nr(&regs), 11);
    assert!(
        regs.rbx >= layout.code_start && regs.rbx < layout.mm_code_start,
        "guest must have jumped into Section 1 bootstrap gadget (rbx={:#x})",
        regs.rbx
    );
    assert_eq!(regs.rip, regs.rbx + 2);

    // 2. Jumping to a `syscall` gadget in Section 2 (MM runtime: `[mm_code_start .. vcpu_code_start)`)
    //    with `rax = SYS_MMAP (9)` MUST ALSO trap via `SECCOMP_RET_TRAP` (never allowed on vCPU thread!).
    let mut regs = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    regs.r8 = layout.mm_code_start;
    regs.r9 = layout.vcpu_code_start;
    regs.r12 = 9; // SYS_MMAP
    regs.r13 = 0;
    regs.r14 = PAGE_SIZE;
    regs.r15 = 7;
    assert_eq!(
        plat.run(vcpu, space, &mut regs),
        Ok(Exit::Syscall),
        "MM-section syscall gadget must trap on vCPU thread via SECCOMP_RET_TRAP, never execute"
    );
    assert_eq!(X86_64::syscall_nr(&regs), 9);
    assert!(
        regs.rbx >= layout.mm_code_start && regs.rbx < layout.vcpu_code_start,
        "guest must have jumped into Section 2 MM gadget (rbx={:#x})",
        regs.rbx
    );
    assert_eq!(regs.rip, regs.rbx + 2);

    // Confirm `code_va` is still intact (SYS_MUNMAP above never ran on host!).
    let mut regs = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    regs.r8 = layout.code_start;
    regs.r9 = layout.mm_code_start;
    regs.r12 = 39; // SYS_GETPID
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(X86_64::syscall_nr(&regs), 39);

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(mem.id).expect("release mem");
}

#[test]
fn systrap_x86_64_ro_mm_req_page_and_hostile_shm_corruption_safety() {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat = SeccompTrapPlatform::with_registry(Arc::clone(&registry))
        .expect("create SeccompTrapPlatform");

    let space = plat.new_address_space().expect("new_address_space");
    let vcpu = plat
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu");
    let layout = plat.debug_stub_layout(space).expect("debug_stub_layout");

    let mem = host
        .alloc_backing(3 * PAGE_SIZE as usize)
        .expect("alloc_backing");
    let code_va = 0x00c6_0000u64;
    let stack_va = 0x00c7_0000u64;
    let extra_va = 0x00c8_0000u64;

    // Code block A (+0x00): write to [rdi] (tests RO MmReqPage fault).
    //   mov dword ptr [rdi], 0xdeadbeef  (c7 07 ef be ad de)
    //   syscall                          (0f 05)
    #[rustfmt::skip]
    let write_ro_code: &[u8] = &[
        0xc7, 0x07, 0xef, 0xbe, 0xad, 0xde,
        0x0f, 0x05,
    ];
    write_region_bytes(mem.base, 0, write_ro_code);

    // Code block B (+0x40): corrupt RW ShmControl fields while guest executes:
    //   rdi = proc_shm_addr or vcpu_shm_addr
    //   - pre-write mm_ack_seq (+0x40) = 0x0000_0003 (attempting to pre-ack next MM RPC)
    //   - write mm_ret (+0x50) = i64::MIN (0x8000_0000_0000_0000)
    //   - write rpc_ret (+0x28) = i64::MIN
    //   - write sig_exit_kind (+0x80) = 0xdead_beef
    //   - mov eax, 39 (SYS_GETPID); syscall
    #[rustfmt::skip]
    let corrupt_shm_code: &[u8] = &[
        0xc7, 0x47, 0x40, 0x03, 0x00, 0x00, 0x00, // mov dword ptr [rdi + 0x40], 3
        0x48, 0xb8, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80, // mov rax, i64::MIN
        0x48, 0x89, 0x47, 0x50,                   // mov qword ptr [rdi + 0x50], rax (mm_ret)
        0x48, 0x89, 0x47, 0x28,                   // mov qword ptr [rdi + 0x28], rax (rpc_ret)
        0xc7, 0x87, 0x80, 0x00, 0x00, 0x00, 0xef, 0xbe, 0xad, 0xde, // mov dword ptr [rdi + 0x80], 0xdeadbeef
        0xb8, 0x27, 0x00, 0x00, 0x00,             // mov eax, 39 (SYS_GETPID)
        0x0f, 0x05,                               // syscall
    ];
    write_region_bytes(mem.base, 0x40, corrupt_shm_code);

    map_backing(
        &plat,
        space,
        code_va,
        mem.id,
        0,
        PAGE_SIZE,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    map_backing(
        &plat,
        space,
        stack_va,
        mem.id,
        PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack");

    // 1. Writing to `MmReqPage` (`mm_seq`, `mm_cmd`, `spin_tsc`, `mm_arg0`) MUST fault `#PF(WRITE)`.
    for off in [0x00u64, 0x04, 0x08, 0x10, 0x18] {
        let mut regs = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE);
        regs.rdi = layout.mm_req_addr + off;
        assert_eq!(
            plat.run(vcpu, space, &mut regs),
            Ok(Exit::Fault {
                addr: layout.mm_req_addr + off,
                access: Access::WRITE,
            }),
            "guest store to RO MmReqPage+{off:#x} MUST fault with Access::WRITE"
        );
    }

    // 2. Hostile guest corruption of RW `ShmControl` (`mm_ack_seq`, `mm_ret=i64::MIN`,
    //    `rpc_ret=i64::MIN`, `sig_exit_kind=0xdeadbeef`) must not panic, cause UB,
    //    or break subsequent MM RPCs.
    //    The MM fields live in the process-wide page, the rest in the vCPU thread's page:
    //    corrupt both with the same block (the other page's offsets hit padding).
    for base in [layout.proc_shm_addr, layout.vcpu_shm_addr] {
        let mut regs = X86_64::init_user_regs(code_va + 0x40, stack_va + PAGE_SIZE);
        regs.rdi = base;
        assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        assert_eq!(X86_64::syscall_nr(&regs), syscall::SYS_GETPID);
    }

    // Subsequent map -> protect -> unmap MUST execute cleanly on Thread 0 despite pre-written mm_ack_seq = 3!
    map_backing(
        &plat,
        space,
        extra_va,
        mem.id,
        2 * PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map extra_va after hostile SHM write");
    plat.protect(space, GuestRange::new(extra_va, PAGE_SIZE), Prot::READ)
        .expect("protect extra_va after hostile SHM write");
    plat.unmap(space, GuestRange::new(extra_va, PAGE_SIZE))
        .expect("unmap extra_va after hostile SHM write");

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space)
        .expect("destroy_address_space");

    // 3. B1 regression (zero-race `mm_sleeping = 0` deadlock under pure futex mode):
    //    Thread 0 sleeps immediately in `FUTEX_WAIT` (`spin_ns = 0`, `mm_sleeping == 1`).
    //    Hostile guest clears `mm_sleeping` (`proc_shm_addr + 0x44 = 0`) and traps cleanly.
    //    The next `map` -> `protect` -> `unmap` MUST recover via timeout `FUTEX_WAKE`
    //    and succeed cleanly rather than hanging forever.
    {
        let pf_plat = SeccompTrapPlatform::with_registry_and_config(
            Arc::clone(&registry),
            SeccompTrapConfig::pure_futex(),
        )
        .expect("create pure-futex SeccompTrapPlatform");
        let s = pf_plat.new_address_space().expect("new_address_space");
        let v = pf_plat
            .new_vcpu(&VcpuConfig {
                id: VcpuId(10),
                cpu_features: Default::default(),
            })
            .expect("new_vcpu");
        let lay = pf_plat.debug_stub_layout(s).expect("layout");

        // Code block C (+0x80): clear shm.mm_sleeping (+0x44 = 0), then SYS_GETPID.
        #[rustfmt::skip]
        let clear_mm_sleep: &[u8] = &[
            0xc7, 0x47, 0x44, 0x00, 0x00, 0x00, 0x00, // mov dword ptr [rdi + 0x44], 0
            0xb8, 0x27, 0x00, 0x00, 0x00,             // mov eax, 39
            0x0f, 0x05,                               // syscall
        ];
        write_region_bytes(mem.base, 0x80, clear_mm_sleep);
        map_backing(
            &pf_plat,
            s,
            code_va,
            mem.id,
            0,
            PAGE_SIZE,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
        map_backing(
            &pf_plat,
            s,
            stack_va,
            mem.id,
            PAGE_SIZE,
            PAGE_SIZE,
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map stack");

        // Give Thread 0 a moment to enter `FUTEX_WAIT` (`mm_sleeping == 1`).
        std::thread::sleep(Duration::from_millis(10));

        let mut r = X86_64::init_user_regs(code_va + 0x80, stack_va + PAGE_SIZE);
        r.rdi = lay.proc_shm_addr;
        assert_eq!(pf_plat.run(v, s, &mut r), Ok(Exit::Syscall));

        let t0 = Instant::now();
        map_backing(
            &pf_plat,
            s,
            extra_va,
            mem.id,
            2 * PAGE_SIZE,
            PAGE_SIZE,
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map must recover after hostile guest cleared mm_sleeping");
        pf_plat
            .protect(s, GuestRange::new(extra_va, PAGE_SIZE), Prot::READ)
            .expect("protect must succeed");
        pf_plat
            .unmap(s, GuestRange::new(extra_va, PAGE_SIZE))
            .expect("unmap must succeed");
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "B1 recovery took too long: {:?}",
            t0.elapsed()
        );

        pf_plat.destroy_vcpu(v).expect("destroy_vcpu");
        pf_plat
            .destroy_address_space(s)
            .expect("destroy_address_space");
    }

    // 4. B2 regressions: hostile guest forging `shm.state = STATE_STUB_DEAD (5)` or
    //    `STATE_STUB_EXIT (4)` (with valid or invalid `sig_exit_kind`) while looping
    //    in `jmp .` MUST NOT deadlock `run()` or `destroy_address_space()`.
    //
    // Code block D (+0xc0):
    //   rdi = vcpu_shm_addr, esi = forged state (4 or 5), edx = forged sig_exit_kind, rcx = forged stub_err
    //   mov qword ptr [rdi + 0x30], rcx    ; stub_err
    //   mov dword ptr [rdi + 0x80], edx    ; sig_exit_kind
    //   mov dword ptr [rdi + 0x00], esi    ; state
    //   jmp .                              ; spin forever without trapping
    #[rustfmt::skip]
    let forge_state_spin: &[u8] = &[
        0x48, 0x89, 0x4f, 0x30,             // mov qword ptr [rdi + 0x30], rcx
        0x89, 0x97, 0x80, 0x00, 0x00, 0x00, // mov dword ptr [rdi + 0x80], edx
        0x89, 0x37,                         // mov dword ptr [rdi], esi
        0xeb, 0xfe,                         // jmp .
    ];
    write_region_bytes(mem.base, 0xc0, forge_state_spin);

    // (4a) Forged STATE_STUB_DEAD (5) with stub_err = i64::MIN -> run() returns Err(EIO)
    //      and kills stub immediately; destroy_address_space() returns cleanly in < 1s.
    // (4b) Forged STATE_STUB_EXIT (4) with invalid sig_exit_kind = 0xdeadbeef -> run()
    //      returns Err(EIO) and kills stub immediately; destroy_address_space() returns < 1s.
    // (4c) Forged STATE_STUB_EXIT (4) with valid sig_exit_kind = EXIT_SYSCALL (1) while
    //      looping in `jmp .` -> destroy_address_space() hits bounded internal RPC timeout,
    //      kills/reaps the compromised stub, and returns cleanly in < 2s.
    for (case_idx, forged_state, forged_kind, forged_err, expect_ok) in [
        (1u32, 5u64, 0u64, i64::MIN as u64, false),
        (2u32, 4u64, 0xdead_beefu64, 0u64, false),
        (3u32, 4u64, 1u64, 0u64, true),
    ] {
        let s = plat.new_address_space().expect("new_address_space");
        let v = plat
            .new_vcpu(&VcpuConfig {
                id: VcpuId(20 + case_idx),
                cpu_features: Default::default(),
            })
            .expect("new_vcpu");
        let lay = plat.debug_stub_layout(s).expect("layout");
        map_backing(
            &plat,
            s,
            code_va,
            mem.id,
            0,
            PAGE_SIZE,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
        map_backing(
            &plat,
            s,
            stack_va,
            mem.id,
            PAGE_SIZE,
            PAGE_SIZE,
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map stack");

        let mut r = X86_64::init_user_regs(code_va + 0xc0, stack_va + PAGE_SIZE);
        r.rdi = lay.vcpu_shm_addr;
        r.rsi = forged_state;
        r.rdx = forged_kind;
        r.rcx = forged_err;
        let run_res = plat.run(v, s, &mut r);
        if expect_ok {
            assert_eq!(run_res, Ok(Exit::Syscall), "case {case_idx}");
        } else {
            assert_eq!(
                run_res,
                Err(PlatformError::Backend(Errno::EIO.raw())),
                "case {case_idx}: forged dead/invalid state must return EIO fail-closed"
            );
        }

        let t0 = Instant::now();
        plat.destroy_address_space(s)
            .expect("destroy_address_space must not deadlock on compromised stub");
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "case {case_idx}: destroy_address_space exceeded bound ({:?})",
            t0.elapsed()
        );
        plat.destroy_vcpu(v).expect("destroy_vcpu");
    }

    // (4d) B2-bypass regression: hostile guest forges STATE_STUB_EXIT (4) + EXIT_SYSCALL (1),
    //      waits deterministically until the warden consumes `state == 4` and issues the next
    //      internal RPC (`shm.state == STATE_WARDEN_CMD (2)` inside `destroy_address_space()`),
    //      then loops toggling `shm.state` between STATE_WARDEN_CMD (2) and STATE_STUB_RUNNING (3)
    //      so `futex_wait_timeout` keeps returning `EAGAIN` instead of `ETIMEDOUT`.
    //      `destroy_address_space()` MUST still hit `INTERNAL_RPC_TIMEOUT_NS` unconditionally
    //      and kill/reap the stub in < 2s.
    //
    // Code block E (+0x100):
    //   rdi = vcpu_shm_addr
    //   00..0a: c7 87 80 00 00 00 01 00 00 00  mov dword ptr [rdi + 0x80], 1  ; sig_exit_kind = EXIT_SYSCALL
    //   0a..10: c7 07 04 00 00 00              mov dword ptr [rdi], 4         ; state = STATE_STUB_EXIT
    // wait_warden (0x10):
    //   10..12: f3 90                          pause
    //   12..15: 83 3f 02                       cmp dword ptr [rdi], 2         ; wait until warden writes STATE_WARDEN_CMD (2)
    //   15..17: 75 f9                          jne wait_warden (0x17 - 7 = 0x10)
    //   17..1c: b8 02 00 00 00                 mov eax, 2
    // toggle (0x1c):
    //   1c..1e: 89 07                          mov dword ptr [rdi], eax
    //   1e..21: 83 f0 01                       xor eax, 1                     ; 2 <-> 3
    //   21..23: eb f9                          jmp toggle (0x23 - 7 = 0x1c)
    #[rustfmt::skip]
    let forge_toggle_state: &[u8] = &[
        0xc7, 0x87, 0x80, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
        0xc7, 0x07, 0x04, 0x00, 0x00, 0x00,
        0xf3, 0x90,
        0x83, 0x3f, 0x02,
        0x75, 0xf9,
        0xb8, 0x02, 0x00, 0x00, 0x00,
        0x89, 0x07,
        0x83, 0xf0, 0x01,
        0xeb, 0xf9,
    ];
    write_region_bytes(mem.base, 0x100, forge_toggle_state);
    {
        let s = plat.new_address_space().expect("new_address_space");
        let v = plat
            .new_vcpu(&VcpuConfig {
                id: VcpuId(29),
                cpu_features: Default::default(),
            })
            .expect("new_vcpu");
        let lay = plat.debug_stub_layout(s).expect("layout");
        map_backing(
            &plat,
            s,
            code_va,
            mem.id,
            0,
            PAGE_SIZE,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
        map_backing(
            &plat,
            s,
            stack_va,
            mem.id,
            PAGE_SIZE,
            PAGE_SIZE,
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map stack");

        let mut r = X86_64::init_user_regs(code_va + 0x100, stack_va + PAGE_SIZE);
        r.rdi = lay.vcpu_shm_addr;
        assert_eq!(plat.run(v, s, &mut r), Ok(Exit::Syscall));

        let t0 = Instant::now();
        plat.destroy_address_space(s)
            .expect("destroy_address_space must defeat EAGAIN shm.state toggle attack");
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "case 4d (EAGAIN toggle): destroy_address_space exceeded bound ({:?})",
            t0.elapsed()
        );
        plat.destroy_vcpu(v).expect("destroy_vcpu");
    }

    host.release_region(mem.id).expect("release mem");
}
