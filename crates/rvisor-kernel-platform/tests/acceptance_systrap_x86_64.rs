//! Acceptance and regression tests for the Linux x86-64 `SeccompTrapPlatform`
//! (`SECCOMP_RET_TRAP`) backend.

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{
    SI_KERNEL, SIGBUS, SIGFPE, SIGILL, SIGKILL, SIGSEGV, SIGSYS, SIGTRAP,
};
use rvisor_kernel_arch::x86_64::{
    FXSAVE_FP_LAYOUT, FpState, PAGE_SIZE, SIGRETURN_TRAMPOLINE, X86_64, X86_64_LAYOUT, eflags,
    syscall,
};
use rvisor_kernel_arch::{Arch, ArchKind};
use rvisor_kernel_core::{
    Access, CacheMode, DeviceRange, Exit, ExtentRun, GuestRange, Host, MapSource, Platform,
    PlatformError, Prot, RegionId, SignalInfo, SpaceId, VcpuConfig, VcpuId,
};
use rvisor_kernel_platform::{BackingRegistry, LinuxHost, SeccompTrapConfig, SeccompTrapPlatform};

/// Bytes enough for any platform's `get_fp_state`.
const FP_BUF: usize = 4096;

/// `fp` as an image of `plat`'s FP layout: x87 and SSE from `fp`, the rest initial.
fn fx_image<P: Platform + ?Sized>(plat: &P, fp: &FpState) -> Vec<u8> {
    rvisor_kernel_arch::x86_64::xsave_image(fp, None, plat.caps().fp_state.size as usize)
}

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let pid = std::process::id();
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rvisor-systrap-{tag}-{pid}-{seq}"));
        fs::create_dir_all(&path).expect("create isolated temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write_region_bytes(base: usize, offset: usize, bytes: &[u8]) {
    // SAFETY: Caller provides a valid writable `HostRegion` base with sufficient length.
    unsafe {
        core::ptr::copy_nonoverlapping(bytes.as_ptr(), (base + offset) as *mut u8, bytes.len());
    }
}

fn read_region_u64(base: usize, offset: usize) -> u64 {
    // SAFETY: Caller provides a valid readable `HostRegion` base with sufficient length.
    unsafe { core::ptr::read_volatile((base + offset) as *const u64) }
}

fn write_region_u64(base: usize, offset: usize, val: u64) {
    // SAFETY: Caller provides a valid writable `HostRegion` base with sufficient length.
    unsafe { core::ptr::write_volatile((base + offset) as *mut u64, val) }
}

fn map_backing(
    plat: &dyn Platform,
    space: SpaceId,
    guest_addr: u64,
    region: RegionId,
    offset: u64,
    len: u64,
    prot: Prot,
) -> Result<(), PlatformError> {
    plat.map(
        space,
        GuestRange::new(guest_addr, len),
        MapSource::Extents(ExtentRun {
            region,
            offset,
            len,
        }),
        prot,
    )
}

unsafe extern "C" {
    fn kill(pid: core::ffi::c_int, sig: core::ffi::c_int) -> core::ffi::c_int;
    fn prctl(
        option: core::ffi::c_int,
        arg2: core::ffi::c_ulong,
        arg3: core::ffi::c_ulong,
        arg4: core::ffi::c_ulong,
        arg5: core::ffi::c_ulong,
    ) -> core::ffi::c_int;
    fn waitpid(
        pid: core::ffi::c_int,
        status: *mut core::ffi::c_int,
        options: core::ffi::c_int,
    ) -> core::ffi::c_int;
    fn waitid(
        idtype: core::ffi::c_int,
        id: core::ffi::c_uint,
        infop: *mut [u64; 16],
        options: core::ffi::c_int,
    ) -> core::ffi::c_int;
}

#[test]
fn systrap_x86_64_syscall_trap_regs_tls_and_thread_movability() {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat = Arc::new(
        SeccompTrapPlatform::with_registry(Arc::clone(&registry))
            .expect("create SeccompTrapPlatform with isolated BackingRegistry"),
    );
    assert_eq!(plat.config(), SeccompTrapConfig::default());
    assert!(Arc::ptr_eq(&plat.registry(), &registry));
    let dyn_plat: &dyn Platform = plat.as_ref();

    // Verify PlatformCaps and dirty tracking contract.
    let caps = dyn_plat.caps();
    assert_eq!(caps.arch, ArchKind::X86_64);
    assert!(!caps.cpu_feature_masking);
    assert!(!caps.native_dirty_tracking);
    assert!(caps.precise_fault_access);
    assert!(caps.device_mapping);
    assert!(caps.vcpu_thread_movable);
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

    let space = dyn_plat.new_address_space().expect("new_address_space");
    let vcpu = dyn_plat
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu");

    // Verify stub process starts with ZERO mappings below X86_64_LAYOUT.stub_reserved.start
    // and ONLY fds 3 (STUB_SOCK_FD) and 4 (MM reply memfd) open (no leaked fds 0, 1, 2 or parent fds).
    let stub_pid = plat.stub_pid(space).expect("stub pid");
    let maps = fs::read_to_string(format!("/proc/{stub_pid}/maps")).expect("read stub maps");
    for line in maps.lines() {
        let range = line.split_whitespace().next().unwrap_or("");
        if let Some((lo_hex, _)) = range.split_once('-') {
            let lo = u64::from_str_radix(lo_hex, 16).unwrap_or(0);
            if lo < X86_64_LAYOUT.stub_reserved.end {
                assert!(
                    lo >= X86_64_LAYOUT.stub_reserved.start,
                    "stub mapping outside stub_reserved before Platform::map: {line}"
                );
            }
        }
    }
    let mut open_fds: Vec<String> = fs::read_dir(format!("/proc/{stub_pid}/fd"))
        .expect("read stub /proc/fd")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    open_fds.sort();
    assert_eq!(
        open_fds,
        vec!["3".to_owned(), "4".to_owned()],
        "stub must close fds 0, 1, 2 and all inherited warden fds (3 = socket, 4 = MM reply memfd)"
    );

    // Allocate 3 guest pages: code (0x10_0000), stack (0x11_0000), TLS (0x12_0000).
    let mem = host
        .alloc_backing(3 * PAGE_SIZE as usize)
        .expect("alloc_backing");
    let code_va = 0x0010_0000u64;
    let stack_va = 0x0011_0000u64;
    let tls_va = 0x0012_0000u64;

    // Place a sentinel value at TLS + 0x18.
    let tls_magic = 0x0123_4567_89ab_cdefu64;
    write_region_u64(mem.base, 2 * PAGE_SIZE as usize + 0x18, tls_magic);

    // Guest code:
    //   mov rbx, qword ptr fs:[0x18]  (64 48 8b 1c 25 18 00 00 00)
    //   syscall                       (0f 05)
    //   add rax, rbx                  (48 01 d8)
    //   mov rdi, rax                  (48 89 c7)
    //   mov eax, 60                   (b8 3c 00 00 00)  ; SYS_EXIT
    //   syscall                       (0f 05)
    #[rustfmt::skip]
    let code: &[u8] = &[
        0x64, 0x48, 0x8b, 0x1c, 0x25, 0x18, 0x00, 0x00, 0x00,
        0x0f, 0x05,
        0x48, 0x01, 0xd8,
        0x48, 0x89, 0xc7,
        0xb8, 0x3c, 0x00, 0x00, 0x00,
        0x0f, 0x05,
    ];
    write_region_bytes(mem.base, 0, code);

    map_backing(
        dyn_plat,
        space,
        code_va,
        mem.id,
        0,
        PAGE_SIZE,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    map_backing(
        dyn_plat,
        space,
        stack_va,
        mem.id,
        PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack");
    map_backing(
        dyn_plat,
        space,
        tls_va,
        mem.id,
        2 * PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map tls");

    let mut regs = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    regs.rax = syscall::SYS_WRITE; // 1
    regs.rdi = 0x11;
    regs.rsi = 0x22;
    regs.rdx = 0x33;
    regs.r10 = 0x44;
    regs.r8 = 0x55;
    regs.r9 = 0x66;
    X86_64::set_tls(&mut regs, tls_va);

    // Run vCPU from a DIFFERENT OS thread to verify `vcpu_thread_movable == true`.
    let plat_clone = Arc::clone(&plat);
    let regs_after = std::thread::spawn(move || {
        let mut r = regs;
        let exit1 = plat_clone.run(vcpu, space, &mut r).expect("run 1");
        assert_eq!(exit1, Exit::Syscall);
        assert_eq!(X86_64::syscall_nr(&r), syscall::SYS_WRITE);
        assert_eq!(r.rax, syscall::SYS_WRITE);
        assert_eq!(
            X86_64::syscall_args(&r),
            [0x11, 0x22, 0x33, 0x44, 0x55, 0x66]
        );
        assert_eq!(r.rbx, tls_magic, "guest must read TLS via fs:[0x18]");
        assert_eq!(X86_64::tls(&r), tls_va, "fs_base must be preserved");
        assert_eq!(r.rip, code_va + 11);

        // Return 0x100 from syscall 1 and continue to syscall 2.
        X86_64::set_syscall_ret(&mut r, 0x100);
        let exit2 = plat_clone.run(vcpu, space, &mut r).expect("run 2");
        assert_eq!(exit2, Exit::Syscall);
        assert_eq!(X86_64::syscall_nr(&r), syscall::SYS_EXIT);
        assert_eq!(r.rax, syscall::SYS_EXIT);
        assert_eq!(r.rdi, tls_magic.wrapping_add(0x100));
        assert_eq!(X86_64::tls(&r), tls_va);
        r
    })
    .join()
    .expect("worker thread join");

    assert_eq!(regs_after.rdi, tls_magic.wrapping_add(0x100));

    dyn_plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    dyn_plat
        .destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(mem.id).expect("release mem");
}

#[test]
fn systrap_x86_64_fp_state_roundtrip_and_lazy_preservation() {
    for config in [
        SeccompTrapConfig::default(),
        SeccompTrapConfig::pure_futex(),
    ] {
        let host = LinuxHost::new();
        let plat = SeccompTrapPlatform::with_config(config).expect("create SeccompTrapPlatform");
        let space = plat.new_address_space().expect("new_address_space");
        let vcpu = plat
            .new_vcpu(&VcpuConfig::default())
            .expect("new_vcpu default");

        // Reject undersized FP buffers.
        let mut small = [0u8; 64];
        assert_eq!(
            plat.get_fp_state(vcpu, &mut small),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(
            plat.set_fp_state(vcpu, &small),
            Err(PlatformError::InvalidArgument)
        );

        let mem = host
            .alloc_backing(2 * PAGE_SIZE as usize)
            .expect("alloc_backing");
        let code_va = 0x0020_0000u64;
        let stack_va = 0x0021_0000u64;

        // Guest code:
        //   loop:
        //     paddq xmm0, xmm1   (66 0f d4 c1)
        //     mov eax, 39        (b8 27 00 00 00)
        //     syscall            (0f 05)
        //     jmp loop           (eb f3)
        #[rustfmt::skip]
        let code: &[u8] = &[
            0x66, 0x0f, 0xd4, 0xc1,
            0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05,
            0xeb, 0xf3,
        ];
        write_region_bytes(mem.base, 0, code);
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

        let mut init_fp = FpState::default_user();
        init_fp.xmm_space[0] = [0x1111_2222_3333_4444, 0x5555_6666_7777_8888];
        init_fp.xmm_space[1] = [0x0000_0000_0000_0010, 0x0000_0000_0000_0020];
        init_fp.xmm_space[15] = [0xfeed_face_dead_beef, 0xcafe_babe_1234_5678];

        plat.set_fp_state(vcpu, &fx_image(&plat, &init_fp))
            .expect("set_fp_state");

        let mut regs = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE);

        // Run 1: loads initial FP state into stub signal frame, executes paddq, traps.
        assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        let mut out1 = vec![0u8; FP_BUF];
        plat.get_fp_state(vcpu, &mut out1).expect("get_fp_state 1");
        let fp1 = FpState::from_le_bytes(out1[..FpState::FXSAVE_SIZE].try_into().unwrap());
        assert_eq!(
            fp1.xmm_space[0],
            [
                init_fp.xmm_space[0][0].wrapping_add(init_fp.xmm_space[1][0]),
                init_fp.xmm_space[0][1].wrapping_add(init_fp.xmm_space[1][1]),
            ]
        );
        assert_eq!(fp1.xmm_space[1], init_fp.xmm_space[1]);
        assert_eq!(fp1.xmm_space[15], init_fp.xmm_space[15]);

        // Run 2 (WITHOUT calling set_fp_state): verifies live XMM state stays intact across traps.
        assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        let mut out2 = vec![0u8; FP_BUF];
        plat.get_fp_state(vcpu, &mut out2).expect("get_fp_state 2");
        let fp2 = FpState::from_le_bytes(out2[..FpState::FXSAVE_SIZE].try_into().unwrap());
        assert_eq!(
            fp2.xmm_space[0],
            [
                fp1.xmm_space[0][0].wrapping_add(init_fp.xmm_space[1][0]),
                fp1.xmm_space[0][1].wrapping_add(init_fp.xmm_space[1][1]),
            ]
        );
        assert_eq!(fp2.xmm_space[15], init_fp.xmm_space[15]);

        // Run 3: update FP state while paused.
        let mut updated_fp = fp2;
        updated_fp.xmm_space[0] = [0xaaaa_bbbb_cccc_dddd, 0x1234_5678_9abc_def0];
        plat.set_fp_state(vcpu, &fx_image(&plat, &updated_fp))
            .expect("set_fp_state 3");
        assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        let mut out3 = vec![0u8; FP_BUF];
        plat.get_fp_state(vcpu, &mut out3).expect("get_fp_state 3");
        let fp3 = FpState::from_le_bytes(out3[..FpState::FXSAVE_SIZE].try_into().unwrap());
        assert_eq!(
            fp3.xmm_space[0],
            [
                updated_fp.xmm_space[0][0].wrapping_add(init_fp.xmm_space[1][0]),
                updated_fp.xmm_space[0][1].wrapping_add(init_fp.xmm_space[1][1]),
            ]
        );

        plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
        plat.destroy_address_space(space)
            .expect("destroy_address_space");
        host.release_region(mem.id).expect("release mem");
    }
}

#[test]
fn systrap_x86_64_precise_fault_access_and_signal_info() {
    let host = LinuxHost::new();
    let plat = SeccompTrapPlatform::new().expect("create SeccompTrapPlatform");
    let space = plat.new_address_space().expect("new_address_space");
    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    let mem = host
        .alloc_backing(3 * PAGE_SIZE as usize)
        .expect("alloc_backing");
    let code_va = 0x0030_0000u64;
    let ro_data_va = 0x0031_0000u64;
    let stack_va = 0x0032_0000u64;

    // Code slots at known offsets:
    //   +0x00: mov rax, [r8]      (49 8b 00)              -> READ fault
    //   +0x10: mov [r8], rax      (49 89 00)              -> WRITE fault
    //   +0x20: ud2                (0f 0b)                 -> SIGILL
    //   +0x30: int3               (cc)                    -> SIGTRAP
    write_region_bytes(mem.base, 0x00, &[0x49, 0x8b, 0x00]);
    write_region_bytes(mem.base, 0x10, &[0x49, 0x89, 0x00]);
    write_region_bytes(mem.base, 0x20, &[0x0f, 0x0b]);
    write_region_bytes(mem.base, 0x30, &[0xcc]);
    // Put a `nop; syscall` on ro_data_va (mapped READ only, NOT EXEC) for EXEC fault.
    write_region_bytes(mem.base, PAGE_SIZE as usize, &[0x90, 0x0f, 0x05]);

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
        ro_data_va,
        mem.id,
        PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ,
    )
    .expect("map ro_data");
    map_backing(
        &plat,
        space,
        stack_va,
        mem.id,
        2 * PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack");

    // 1. Unmapped READ -> Access::READ
    let unmapped_va = 0x0040_0128u64;
    let mut regs = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    regs.r8 = unmapped_va;
    assert_eq!(
        plat.run(vcpu, space, &mut regs),
        Ok(Exit::Fault {
            addr: unmapped_va,
            access: Access::READ,
        })
    );
    assert_eq!(regs.rip, code_va);

    // 2. Write to READ-ONLY page -> Access::WRITE
    regs = X86_64::init_user_regs(code_va + 0x10, stack_va + PAGE_SIZE);
    regs.r8 = ro_data_va + 0x40;
    regs.rax = 0x1234;
    assert_eq!(
        plat.run(vcpu, space, &mut regs),
        Ok(Exit::Fault {
            addr: ro_data_va + 0x40,
            access: Access::WRITE,
        })
    );
    assert_eq!(regs.rip, code_va + 0x10);

    // 3. Instruction fetch from non-executable page -> Access::EXEC
    regs = X86_64::init_user_regs(ro_data_va, stack_va + PAGE_SIZE);
    assert_eq!(
        plat.run(vcpu, space, &mut regs),
        Ok(Exit::Fault {
            addr: ro_data_va,
            access: Access::EXEC,
        })
    );
    assert_eq!(regs.rip, ro_data_va);

    // 4. `ud2` -> Exit::Signal(SIGILL)
    regs = X86_64::init_user_regs(code_va + 0x20, stack_va + PAGE_SIZE);
    let sig_ill = plat.run(vcpu, space, &mut regs).expect("run ud2");
    match sig_ill {
        Exit::Signal(info) => {
            assert_eq!(info.signo, SIGILL);
            assert_eq!(info.addr, code_va + 0x20);
        }
        other => panic!("expected Exit::Signal(SIGILL), got {other:?}"),
    }

    // 5. `int3` -> Exit::Signal(SIGTRAP)
    regs = X86_64::init_user_regs(code_va + 0x30, stack_va + PAGE_SIZE);
    let sig_trap = plat.run(vcpu, space, &mut regs).expect("run int3");
    match sig_trap {
        Exit::Signal(info) => {
            assert_eq!(info.signo, SIGTRAP);
            assert!(info.code != 0);
        }
        other => panic!("expected Exit::Signal(SIGTRAP), got {other:?}"),
    }

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(mem.id).expect("release mem");
}

#[test]
fn systrap_x86_64_map_protect_unmap_and_readonly_file_offset() {
    let host = LinuxHost::new();
    let plat = SeccompTrapPlatform::new().expect("create SeccompTrapPlatform");
    let space = plat.new_address_space().expect("new_address_space");
    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    let mem = host
        .alloc_backing(3 * PAGE_SIZE as usize)
        .expect("alloc_backing");
    let code_va = 0x0050_0000u64;
    let data_va = 0x0051_0000u64;
    let stack_va = 0x0052_0000u64;

    // +0x00: mov [r8], rax; syscall   (49 89 00 0f 05)
    // +0x10: mov rbx, [r8]; syscall   (49 8b 18 0f 05)
    write_region_bytes(mem.base, 0x00, &[0x49, 0x89, 0x00, 0x0f, 0x05]);
    write_region_bytes(mem.base, 0x10, &[0x49, 0x8b, 0x18, 0x0f, 0x05]);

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
        data_va,
        mem.id,
        PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map data RW");
    map_backing(
        &plat,
        space,
        stack_va,
        mem.id,
        2 * PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack");

    // 1. Guest write to RW mapping succeeds and is visible in shared memfd.
    let sentinel = 0xdead_beef_cafe_babeu64;
    let mut regs = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    regs.r8 = data_va + 0x80;
    regs.rax = sentinel;
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(
        read_region_u64(mem.base, PAGE_SIZE as usize + 0x80),
        sentinel
    );

    // 2. Synchronous protect -> READ; next guest write faults with Access::WRITE.
    plat.protect(space, GuestRange::new(data_va, PAGE_SIZE), Prot::READ)
        .expect("protect READ");
    regs = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    regs.r8 = data_va + 0x80;
    regs.rax = 0x9999;
    assert_eq!(
        plat.run(vcpu, space, &mut regs),
        Ok(Exit::Fault {
            addr: data_va + 0x80,
            access: Access::WRITE,
        })
    );
    assert_eq!(
        read_region_u64(mem.base, PAGE_SIZE as usize + 0x80),
        sentinel
    );

    // Reading the READ-protected page still works.
    regs = X86_64::init_user_regs(code_va + 0x10, stack_va + PAGE_SIZE);
    regs.r8 = data_va + 0x80;
    regs.rax = syscall::SYS_GETPID;
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(regs.rbx, sentinel);

    // 3. Synchronous unmap -> next guest read faults with Access::READ.
    plat.unmap(space, GuestRange::new(data_va, PAGE_SIZE))
        .expect("unmap data");
    regs = X86_64::init_user_regs(code_va + 0x10, stack_va + PAGE_SIZE);
    regs.r8 = data_va + 0x80;
    assert_eq!(
        plat.run(vcpu, space, &mut regs),
        Ok(Exit::Fault {
            addr: data_va + 0x80,
            access: Access::READ,
        })
    );

    // 4. Verify `entry.fd_offset + run.offset` on a `RegionKind::PrivateFile` backing
    //    and confirm `MAP_PRIVATE` CoW writes never modify the underlying file on disk.
    let tmp = TempDir::new("ro-file");
    let file_path = tmp.0.join("ro.bin");
    let file_magic = 0x1122_3344_5566_7788u64;
    {
        let mut f = File::create(&file_path).expect("create ro file");
        let mut buf = vec![0u8; 3 * PAGE_SIZE as usize];
        buf[2 * PAGE_SIZE as usize..2 * PAGE_SIZE as usize + 8]
            .copy_from_slice(&file_magic.to_le_bytes());
        f.write_all(&buf).expect("write ro file");
        f.sync_all().expect("sync ro file");
    }
    let src_id = host
        .register_readonly_file(File::open(&file_path).expect("open ro"))
        .expect("register_readonly_file");
    let ro_reg = host
        .map_readonly_private(src_id, PAGE_SIZE, 2 * PAGE_SIZE as usize)
        .expect("map_readonly_private with file_offset = PAGE_SIZE");

    // Mapping with run.offset = PAGE_SIZE resolves to file offset 2*PAGE_SIZE.
    map_backing(
        &plat,
        space,
        data_va,
        ro_reg.id,
        PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ,
    )
    .expect("map ro private with offset");
    regs = X86_64::init_user_regs(code_va + 0x10, stack_va + PAGE_SIZE);
    regs.r8 = data_va;
    regs.rax = syscall::SYS_GETPID;
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(regs.rbx, file_magic);

    // Writable mapping of `PrivateFile` uses `MAP_PRIVATE` CoW: guest write succeeds
    // privately in the stub while the file on disk remains unmodified.
    map_backing(
        &plat,
        space,
        data_va,
        ro_reg.id,
        PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map PrivateFile RW CoW");
    regs = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    regs.r8 = data_va;
    regs.rax = 0x9999_8888_7777_6666u64;
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    let on_disk = fs::read(&file_path).expect("read back ro.bin");
    assert_eq!(
        u64::from_le_bytes(
            on_disk[2 * PAGE_SIZE as usize..2 * PAGE_SIZE as usize + 8]
                .try_into()
                .unwrap()
        ),
        file_magic,
        "MAP_PRIVATE CoW write must never modify source file on disk"
    );

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(ro_reg.id).expect("release ro_reg");
    host.unregister_source(src_id).expect("unregister source");
    host.release_region(mem.id).expect("release mem");
}

#[test]
fn systrap_x86_64_kick_prelatched_and_inflight() {
    for config in [
        SeccompTrapConfig::default(),
        SeccompTrapConfig::pure_futex(),
    ] {
        let host = LinuxHost::new();
        let plat =
            Arc::new(SeccompTrapPlatform::with_config(config).expect("create SeccompTrapPlatform"));
        let space = plat.new_address_space().expect("new_address_space");
        let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

        let mem = host
            .alloc_backing(2 * PAGE_SIZE as usize)
            .expect("alloc_backing");
        let code_va = 0x0060_0000u64;
        let stack_va = 0x0061_0000u64;

        // +0x00: mov eax, 39; syscall (7B)
        // +0x07: jmp .                (eb fe, infinite loop)
        // +0x09: mov eax, 39; syscall (7B, follow-up syscall after kick)
        #[rustfmt::skip]
        let code: &[u8] = &[
            0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05,
            0xeb, 0xfe,
            0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05,
        ];
        write_region_bytes(mem.base, 0, code);
        map_backing(
            plat.as_ref(),
            space,
            code_va,
            mem.id,
            0,
            PAGE_SIZE,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
        map_backing(
            plat.as_ref(),
            space,
            stack_va,
            mem.id,
            PAGE_SIZE,
            PAGE_SIZE,
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map stack");

        // 1. Pre-latched kick before run() must return Exit::Kicked immediately.
        let mut regs = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE);
        plat.kick(vcpu).expect("pre-latched kick");
        assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Kicked));
        assert_eq!(regs.rip, code_va);

        // Execute first syscall to reach `jmp .`.
        assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        assert_eq!(regs.rip, code_va + 7);

        // 2. In-flight kick interrupting `jmp .` from another thread.
        let plat_kicker = Arc::clone(&plat);
        let kicker = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(5));
            plat_kicker.kick(vcpu).expect("in-flight kick");
        });

        let start = Instant::now();
        let exit = plat.run(vcpu, space, &mut regs).expect("run infinite loop");
        let elapsed = start.elapsed();
        kicker.join().expect("kicker thread join");

        assert_eq!(exit, Exit::Kicked);
        assert_eq!(regs.rip, code_va + 7);
        assert!(
            elapsed < Duration::from_secs(2),
            "in-flight kick took too long: {elapsed:?}"
        );

        // 3. Subsequent run past the loop traps cleanly with no stale KICK_SIG (64).
        regs.rip = code_va + 9;
        assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        assert_eq!(X86_64::syscall_nr(&regs), syscall::SYS_GETPID);

        plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
        plat.destroy_address_space(space)
            .expect("destroy_address_space");
        host.release_region(mem.id).expect("release mem");
    }
}

#[test]
fn systrap_x86_64_rule_h2_layout_and_sigreturn_trampoline() {
    let host = LinuxHost::new();
    let plat = SeccompTrapPlatform::new().expect("create SeccompTrapPlatform");
    assert_eq!(plat.layout(), X86_64_LAYOUT);

    let space = plat.new_address_space().expect("new_address_space");
    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    let shareable = host
        .alloc_backing(2 * PAGE_SIZE as usize)
        .expect("alloc_backing");
    let private = host
        .alloc_region(PAGE_SIZE as usize)
        .expect("alloc_region private");

    // Reject private anonymous Host::alloc_region backing.
    assert_eq!(
        map_backing(
            &plat,
            space,
            0x0010_0000,
            private.id,
            0,
            PAGE_SIZE,
            Prot::READ,
        ),
        Err(PlatformError::InvalidArgument)
    );

    // Reject a Device mapping of an id that was never registered (`device_mmio.rs`
    // covers registered ones).
    assert_eq!(
        plat.map(
            space,
            GuestRange::new(0x0010_0000, PAGE_SIZE),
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

    // Reject low_reserved, stub_reserved, non-trampoline vdso_reserved, unaligned, non-canonical.
    for bad_addr in [
        0x0u64,
        0x1000,
        X86_64_LAYOUT.low_reserved.end - PAGE_SIZE,
        X86_64_LAYOUT.vdso_reserved.start + PAGE_SIZE,
        X86_64_LAYOUT.stub_reserved.start,
        0x0000_7f70_0000_0000,
        X86_64_LAYOUT.stub_reserved.end - PAGE_SIZE,
        0x0000_8000_0000_0000,
        0x0010_0123, // unaligned
    ] {
        assert_eq!(
            map_backing(
                &plat,
                space,
                bad_addr,
                shareable.id,
                0,
                PAGE_SIZE,
                Prot::READ,
            ),
            Err(PlatformError::InvalidAddress),
            "expected InvalidAddress for bad_addr={bad_addr:#x}"
        );
    }

    // Permit exact sigreturn_trampoline_page mapped RX and execute SIGRETURN_TRAMPOLINE.
    write_region_bytes(shareable.base, 0, SIGRETURN_TRAMPOLINE);
    map_backing(
        &plat,
        space,
        X86_64_LAYOUT.sigreturn_trampoline_page,
        shareable.id,
        0,
        PAGE_SIZE,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map sigreturn_trampoline_page");

    let stack_va = 0x0070_0000u64;
    map_backing(
        &plat,
        space,
        stack_va,
        shareable.id,
        PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack");

    let mut regs = X86_64::init_user_regs(
        X86_64_LAYOUT.sigreturn_trampoline_addr,
        stack_va + PAGE_SIZE,
    );
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(X86_64::syscall_nr(&regs), syscall::SYS_RT_SIGRETURN);
    assert_eq!(regs.rax, syscall::SYS_RT_SIGRETURN);
    assert_eq!(
        regs.rip,
        X86_64_LAYOUT.sigreturn_trampoline_addr + SIGRETURN_TRAMPOLINE.len() as u64
    );

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(private.id).expect("release private");
    host.release_region(shareable.id)
        .expect("release shareable");
}

#[test]
fn systrap_x86_64_clean_stub_reap_on_destroy_and_drop() {
    // PID-reuse-safe reap assertion (m4): verifies `waitpid(pid, WNOHANG) == -1 && ECHILD`,
    // and if `/proc/{pid}/stat` exists (OS PID reuse by another process), checks its ppid != ours.
    fn assert_pid_fully_reaped(pid: i32) {
        let mut status: core::ffi::c_int = 0;
        // SAFETY: `waitpid` with `WNOHANG` checks whether `pid` is still an unreaped child.
        let rc = unsafe {
            waitpid(pid, &raw mut status, 1 /* WNOHANG */)
        };
        let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        assert!(
            rc == -1 && err == Errno::ECHILD.raw(),
            "stub pid {pid} was not reaped: waitpid returned {rc}, errno={err}"
        );

        let our_pid = std::process::id();
        if let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat"))
            && let Some(after_comm) = stat.rsplit_once(')').map(|(_, rest)| rest)
        {
            let mut fields = after_comm.split_whitespace();
            let _state = fields.next();
            if let Some(ppid_str) = fields.next()
                && let Ok(ppid) = ppid_str.parse::<u32>()
            {
                assert_ne!(
                    ppid, our_pid,
                    "stub pid {pid} is still a child of our process: {stat}"
                );
            }
        }
    }

    /// Whether `pid` is still a child of this process (alive or a zombie), without reaping it.
    fn is_our_child(pid: i32) -> bool {
        fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|stat| {
                let rest = stat.rsplit_once(')')?.1.to_owned();
                rest.split_whitespace().nth(1)?.parse::<u32>().ok()
            })
            .is_some_and(|ppid| ppid == std::process::id())
    }

    /// Whether our child `pid` has exited (reapable, or already reaped), without reaping it.
    fn exited(pid: i32) -> bool {
        let mut info = [0u64; 16];
        // SAFETY: `waitid(P_PID, pid, &info, WEXITED | WNOHANG | WNOWAIT)` only reads the
        // child's state into the 128-byte `siginfo_t` buffer.
        let rc = unsafe { waitid(1, pid as u32, &raw mut info, 4 | 1 | 0x0100_0000) };
        // `si_pid` is the `i32` at byte offset 16; it stays 0 while the child runs. ECHILD:
        // the destroy's own sweep already reaped it.
        let err = std::io::Error::last_os_error().raw_os_error();
        (rc == 0 && info[2] as u32 as i32 == pid) || (rc == -1 && err == Some(Errno::ECHILD.raw()))
    }

    // 1. destroy_address_space kills the stub at once; the next space creation reaps it
    //    (if the destroy's own sweep did not already).
    let plat = SeccompTrapPlatform::new().expect("create plat 1");
    let space1 = plat.new_address_space().expect("space 1");
    let pid1 = plat.stub_pid(space1).expect("pid 1");
    assert!(std::path::Path::new(&format!("/proc/{pid1}")).exists());
    plat.destroy_address_space(space1).expect("destroy space 1");
    let start = std::time::Instant::now();
    while !exited(pid1) {
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "stub pid {pid1} still alive 2 s after destroy"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }

    // 2. Drop without calling destroy_address_space reaps synchronously.
    let space2 = plat.new_address_space().expect("space 2");
    assert_pid_fully_reaped(pid1);
    let pid2 = plat.stub_pid(space2).expect("pid 2");
    assert!(std::path::Path::new(&format!("/proc/{pid2}")).exists());
    drop(plat);
    assert_pid_fully_reaped(pid2);

    // 3. A storm of create + destroy leaves a bounded number of unreaped stubs at any
    //    time, and none once the platform is dropped.
    let plat = SeccompTrapPlatform::new().expect("create plat 3");
    let mut pids = Vec::new();
    for _ in 0..64 {
        let space = plat.new_address_space().expect("storm space");
        pids.push(plat.stub_pid(space).expect("storm pid"));
        plat.destroy_address_space(space).expect("storm destroy");
        let unreaped = pids.iter().filter(|&&p| is_our_child(p)).count();
        assert!(unreaped <= 9, "{unreaped} destroyed stubs still unreaped");
    }
    let held = plat.new_address_space().expect("space after storm");
    pids.push(plat.stub_pid(held).expect("pid after storm"));
    drop(plat);
    for pid in pids {
        assert_pid_fully_reaped(pid);
    }
}

/// A stub created right after another space's guest ran and was destroyed (its killed stub
/// not yet reaped) is fresh: no mapping outside `stub_reserved`, only fds 3 and 4, Thread 0
/// under the MM-thread filter and the slot-0 vCPU thread, whose id and filter were taken
/// without `/proc`, under both filters.
#[test]
fn systrap_x86_64_new_stub_is_fresh_after_a_destroyed_one() {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat = SeccompTrapPlatform::with_registry(Arc::clone(&registry)).expect("platform");
    let mem = host
        .alloc_backing(PAGE_SIZE as usize)
        .expect("alloc_backing");
    // `mov eax, 39; syscall` (getpid).
    let code: [u8; 7] = [0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05];
    // SAFETY: `mem.base` is a fresh writable page of the backing.
    unsafe { core::ptr::copy_nonoverlapping(code.as_ptr(), mem.base as *mut u8, code.len()) };

    let first = plat.new_address_space().expect("first space");
    for round in 0..4 {
        let space = plat.new_address_space().expect("space");
        let pid = plat.stub_pid(space).expect("stub pid");

        let maps = fs::read_to_string(format!("/proc/{pid}/maps")).expect("read stub maps");
        for line in maps.lines() {
            let lo = line
                .split_once('-')
                .and_then(|(lo, _)| u64::from_str_radix(lo, 16).ok())
                .unwrap_or(0);
            assert!(
                lo >= X86_64_LAYOUT.stub_reserved.start,
                "round {round}: fresh stub maps {line}"
            );
        }
        let mut fds: Vec<String> = fs::read_dir(format!("/proc/{pid}/fd"))
            .expect("read stub fds")
            .filter_map(|e| Some(e.ok()?.file_name().to_string_lossy().into_owned()))
            .collect();
        fds.sort();
        assert_eq!(fds, ["3", "4"], "round {round}: fresh stub fds");
        // Slot 0 finishes installing its standalone vCPU filter asynchronously after
        // `new_address_space` returns; poll briefly so we verify Thread 0 (1 MM filter) +
        // slot 0 (1 standalone vCPU filter) converge to ["1", "1"] even before `run()`.
        let deadline = Instant::now() + Duration::from_millis(500);
        let counts = loop {
            let mut counts: Vec<String> = fs::read_dir(format!("/proc/{pid}/task"))
                .expect("read stub tasks")
                .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
                .map(|tid: i32| {
                    let status = fs::read_to_string(format!("/proc/{pid}/task/{tid}/status"))
                        .expect("task status");
                    status
                        .lines()
                        .find_map(|l| l.strip_prefix("Seccomp_filters:"))
                        .unwrap_or("?")
                        .trim()
                        .to_owned()
                })
                .collect();
            counts.sort();
            if counts == ["1", "1"] || counts == ["?", "?"] || Instant::now() >= deadline {
                break counts;
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        // Kernels before 5.9 have no `Seccomp_filters` line.
        if counts != ["?", "?"] {
            assert_eq!(
                counts,
                ["1", "1"],
                "round {round}: Thread 0 + slot 0 filters"
            );
        }

        // Run guest code in this space, then destroy it while its stub is still warm.
        map_backing(
            &plat,
            space,
            0x40_0000,
            mem.id,
            0,
            PAGE_SIZE,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
        let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
        let mut regs = X86_64::init_user_regs(0x40_0000, 0x7eff_ff00_0000);
        assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
        plat.destroy_address_space(space).expect("destroy space");
    }
    plat.destroy_address_space(first).expect("destroy first");
    drop(plat);
    host.release_region(mem.id).expect("release backing");
}

#[test]
fn systrap_x86_64_spin_and_futex_smoke() {
    for config in [
        SeccompTrapConfig::pure_futex(),
        SeccompTrapConfig::with_spin_ns(SeccompTrapConfig::DEFAULT_SPIN_NS),
        SeccompTrapConfig::adaptive_spin_ns(SeccompTrapConfig::DEFAULT_SPIN_NS),
    ] {
        let host = LinuxHost::new();
        let plat = SeccompTrapPlatform::with_config(config).expect("create platform");
        assert_eq!(plat.config(), config);
        let space = plat.new_address_space().expect("new_address_space");
        let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

        let mem = host
            .alloc_backing(2 * PAGE_SIZE as usize)
            .expect("alloc_backing");
        let code_va = 0x0080_0000u64;
        let stack_va = 0x0081_0000u64;

        // loop: mov eax, 39; syscall; jmp loop
        #[rustfmt::skip]
        let code: &[u8] = &[
            0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05,
            0xeb, 0xf7,
        ];
        write_region_bytes(mem.base, 0, code);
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

        // Pauses on the warden side and sporadic MM RPCs make spins time out and
        // recover, so the adaptive back-off and the stub's spin hint change state.
        let mut regs = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE);
        let extra_va = 0x0082_0000u64;
        for i in 0..400u64 {
            assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
            assert_eq!(X86_64::syscall_nr(&regs), syscall::SYS_GETPID);
            X86_64::set_syscall_ret(&mut regs, i);
            if i % 64 == 0 {
                std::thread::sleep(Duration::from_micros(300));
            }
            if i % 16 == 0 {
                map_backing(&plat, space, extra_va, mem.id, 0, PAGE_SIZE, Prot::READ)
                    .expect("map extra");
                plat.unmap(space, GuestRange::new(extra_va, PAGE_SIZE))
                    .expect("unmap extra");
            }
        }

        plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
        plat.destroy_address_space(space)
            .expect("destroy_address_space");
        host.release_region(mem.id).expect("release mem");
    }
}

/// Regression test 1 (B5 / m3 / m4): unexpected external `SIGKILL` of a stub
/// while `Platform::run` is executing returns `Err(Backend(ESRCH))` promptly
/// without hanging or triggering PID-reuse kill races.
#[test]
fn systrap_x86_64_unexpected_stub_sigkill_returns_promptly() {
    let host = LinuxHost::new();
    let plat = Arc::new(SeccompTrapPlatform::new().expect("create SeccompTrapPlatform"));
    let space = plat.new_address_space().expect("new_address_space");
    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let stub_pid = plat.stub_pid(space).expect("stub_pid");

    let mem = host
        .alloc_backing(2 * PAGE_SIZE as usize)
        .expect("alloc_backing");
    let code_va = 0x0090_0000u64;
    let stack_va = 0x0091_0000u64;

    // Infinite loop (`jmp .`) so the stub is actively running guest code when killed.
    write_region_bytes(mem.base, 0, &[0xeb, 0xfe]);
    map_backing(
        plat.as_ref(),
        space,
        code_va,
        mem.id,
        0,
        PAGE_SIZE,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    map_backing(
        plat.as_ref(),
        space,
        stack_va,
        mem.id,
        PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack");

    let killer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(15));
        // SAFETY: `stub_pid` is our live child stub process; we intentionally test external SIGKILL.
        let rc = unsafe { kill(stub_pid, SIGKILL) };
        assert_eq!(rc, 0, "kill(stub_pid, SIGKILL) failed");
    });

    let mut regs = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    let start = Instant::now();
    let res = plat.run(vcpu, space, &mut regs);
    let elapsed = start.elapsed();
    killer.join().expect("killer join");

    assert_eq!(
        res,
        Err(PlatformError::Backend(Errno::ESRCH.raw())),
        "expected ESRCH when stub is SIGKILLed mid-run"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "run() took too long to notice SIGKILLed stub: {elapsed:?}"
    );

    // Concurrent kick + destroy after unexpected death must both succeed cleanly.
    plat.kick(vcpu).expect("kick after dead stub");
    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(mem.id).expect("release mem");
}

/// Regression test 2 (B6 / M1 / M5):
/// - Multi-vCPU FP switching + concurrent bidirectional A<->B space migration
///   (verifies zero AB-BA deadlock and exact per-vCPU FP isolation).
/// - `kick(vcpu2)` while `vcpu2` contends on `stub.rpc_lock` behind `vcpu1`
///   (verifies `vcpu1` gets NO spurious `Exit::Kicked` and `vcpu2` does NOT lose its kick).
#[test]
fn systrap_x86_64_multi_vcpu_fp_migration_and_kick_under_contention() {
    let host = LinuxHost::new();
    let plat = Arc::new(SeccompTrapPlatform::new().expect("create SeccompTrapPlatform"));

    let space_a = plat.new_address_space().expect("space_a");
    let space_b = plat.new_address_space().expect("space_b");
    let vcpu1 = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu1");
    let vcpu2 = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu2");

    let mem = host
        .alloc_backing(2 * PAGE_SIZE as usize)
        .expect("alloc_backing");
    let code_va = 0x00a0_0000u64;
    let stack_va = 0x00a1_0000u64;

    // +0x00: paddq xmm0, xmm1; mov eax, 39; syscall; jmp +0x00
    // +0x20: bounded busy loop (`dec rcx; jnz .`), then `mov eax, 39; syscall`
    #[rustfmt::skip]
    let fp_code: &[u8] = &[
        0x66, 0x0f, 0xd4, 0xc1,
        0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05,
        0xeb, 0xf3,
    ];
    #[rustfmt::skip]
    let busy_code: &[u8] = &[
        0x48, 0xff, 0xc9,       // dec rcx
        0x75, 0xfb,             // jnz -5
        0xb8, 0x27, 0x00, 0x00, 0x00,
        0x0f, 0x05,             // syscall
    ];
    write_region_bytes(mem.base, 0x00, fp_code);
    write_region_bytes(mem.base, 0x20, busy_code);

    for sp in [space_a, space_b] {
        map_backing(
            plat.as_ref(),
            sp,
            code_va,
            mem.id,
            0,
            PAGE_SIZE,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
        map_backing(
            plat.as_ref(),
            sp,
            stack_va,
            mem.id,
            PAGE_SIZE,
            PAGE_SIZE,
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map stack");
    }

    // --- Part A: Concurrent A->B and B->A space migration + multi-vCPU FP isolation (B6) ---
    let mut fp1 = FpState::default_user();
    fp1.xmm_space[0] = [0x1000, 0x2000];
    fp1.xmm_space[1] = [1, 2];
    fp1.xmm_space[14] = [0xaaaa_1111_2222_3333, 0xbbbb_4444_5555_6666];
    plat.set_fp_state(vcpu1, &fx_image(&*plat, &fp1))
        .expect("set fp1");

    let mut fp2 = FpState::default_user();
    fp2.xmm_space[0] = [0x9000, 0xa000];
    fp2.xmm_space[1] = [10, 20];
    fp2.xmm_space[14] = [0xcccc_7777_8888_9999, 0xdddd_0000_1111_2222];
    plat.set_fp_state(vcpu2, &fx_image(&*plat, &fp2))
        .expect("set fp2");

    // Seed vcpu1 live in space_a, vcpu2 live in space_b.
    let mut regs1 = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    let mut regs2 = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    assert_eq!(plat.run(vcpu1, space_a, &mut regs1), Ok(Exit::Syscall));
    assert_eq!(plat.run(vcpu2, space_b, &mut regs2), Ok(Exit::Syscall));

    // Concurrently swap vcpu1 (A -> B -> A ...) and vcpu2 (B -> A -> B ...) across 10 barrier-synced rounds.
    const ROUNDS: u64 = 10;
    let barrier = Arc::new(Barrier::new(2));
    let plat1 = Arc::clone(&plat);
    let b1 = Arc::clone(&barrier);
    let t1 = std::thread::spawn(move || {
        let mut r = regs1;
        for round in 0..ROUNDS {
            let target = if round % 2 == 0 { space_b } else { space_a };
            b1.wait();
            assert_eq!(plat1.run(vcpu1, target, &mut r), Ok(Exit::Syscall));
        }
    });
    let plat2 = Arc::clone(&plat);
    let b2 = Arc::clone(&barrier);
    let t2 = std::thread::spawn(move || {
        let mut r = regs2;
        for round in 0..ROUNDS {
            let target = if round % 2 == 0 { space_a } else { space_b };
            b2.wait();
            assert_eq!(plat2.run(vcpu2, target, &mut r), Ok(Exit::Syscall));
        }
    });
    t1.join().expect("migrator 1 join (no AB-BA deadlock)");
    t2.join().expect("migrator 2 join (no AB-BA deadlock)");

    let mut out1 = vec![0u8; FP_BUF];
    let mut out2 = vec![0u8; FP_BUF];
    plat.get_fp_state(vcpu1, &mut out1).expect("get fp1");
    plat.get_fp_state(vcpu2, &mut out2).expect("get fp2");
    let final1 = FpState::from_le_bytes(out1[..FpState::FXSAVE_SIZE].try_into().unwrap());
    let final2 = FpState::from_le_bytes(out2[..FpState::FXSAVE_SIZE].try_into().unwrap());
    let total_steps = 1 + ROUNDS;
    assert_eq!(
        final1.xmm_space[0],
        [0x1000 + total_steps, 0x2000 + 2 * total_steps]
    );
    assert_eq!(final1.xmm_space[14], fp1.xmm_space[14]);
    assert_eq!(
        final2.xmm_space[0],
        [0x9000 + 10 * total_steps, 0xa000 + 20 * total_steps]
    );
    assert_eq!(final2.xmm_space[14], fp2.xmm_space[14]);

    // --- Part B: kick(vcpu2) under `rpc_lock` contention (M1) ---
    // vcpu1 runs a ~40ms bounded busy loop in space_a; vcpu2 enters run(vcpu2, space_a)
    // and blocks on space_a.rpc_lock; main thread kicks vcpu2 while vcpu1 is still inside space_a.
    let v1_started = Arc::new(AtomicBool::new(false));
    let v2_entered = Arc::new(AtomicBool::new(false));

    let plat_v1 = Arc::clone(&plat);
    let v1_flag = Arc::clone(&v1_started);
    let h1 = std::thread::spawn(move || {
        let mut r = X86_64::init_user_regs(code_va + 0x20, stack_va + PAGE_SIZE);
        r.rcx = 80_000_000; // ~30-60ms bounded busy loop
        v1_flag.store(true, Ordering::Release);
        plat_v1.run(vcpu1, space_a, &mut r)
    });

    while !v1_started.load(Ordering::Acquire) {
        std::thread::yield_now();
    }
    std::thread::sleep(Duration::from_millis(5));

    let plat_v2 = Arc::clone(&plat);
    let v2_flag = Arc::clone(&v2_entered);
    let h2 = std::thread::spawn(move || {
        let mut r = X86_64::init_user_regs(code_va + 0x20, stack_va + PAGE_SIZE);
        r.rcx = u64::MAX; // would run effectively forever if kick were lost!
        v2_flag.store(true, Ordering::Release);
        plat_v2.run(vcpu2, space_a, &mut r)
    });

    while !v2_entered.load(Ordering::Acquire) {
        std::thread::yield_now();
    }
    std::thread::sleep(Duration::from_millis(5));
    plat.kick(vcpu2).expect("kick contended vcpu2");

    let exit_v1 = h1.join().expect("v1 thread join");
    let exit_v2 = h2.join().expect("v2 thread join");
    assert_eq!(
        exit_v1,
        Ok(Exit::Syscall),
        "kick(vcpu2) while vcpu2 contends on rpc_lock must NOT spuriously kick vcpu1!"
    );
    assert_eq!(
        exit_v2,
        Ok(Exit::Kicked),
        "kick(vcpu2) while vcpu2 contends on rpc_lock must NOT be lost!"
    );

    plat.destroy_vcpu(vcpu1).expect("destroy vcpu1");
    plat.destroy_vcpu(vcpu2).expect("destroy vcpu2");
    plat.destroy_address_space(space_a)
        .expect("destroy space_a");
    plat.destroy_address_space(space_b)
        .expect("destroy space_b");
    host.release_region(mem.id).expect("release mem");
}

/// Regression test 3 (M3 / M6):
/// - `#GP` (`hlt`) -> `Exit::Signal(SIGSEGV, SI_KERNEL, 0)` (NOT `Exit::Fault`),
/// - Non-canonical `rip` / `fs_base` / `gs_base` and `rip` inside `stub_reserved`,
/// - `SIGFPE` (divide by zero),
/// - `SIGBUS` (read past truncated file backing),
/// - `int 0x80` -> `Exit::Signal(SIGSYS)` (NOT misclassified as 64-bit `Exit::Syscall`),
/// - `eflags::TF` hardware single-stepping -> `Exit::Signal(SIGTRAP)` per guest instruction.
#[test]
fn systrap_x86_64_gp_fpe_bus_int80_and_eflags_tf() {
    let host = LinuxHost::new();
    let plat = SeccompTrapPlatform::new().expect("create SeccompTrapPlatform");
    let space = plat.new_address_space().expect("new_address_space");
    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    let mem = host
        .alloc_backing(2 * PAGE_SIZE as usize)
        .expect("alloc_backing");
    let code_va = 0x00b0_0000u64;
    let stack_va = 0x00b1_0000u64;
    let bus_va = 0x00b2_0000u64;

    // Code snippets:
    //   +0x00: hlt                             (f4)                 -> #GP (SIGSEGV, SI_KERNEL)
    //   +0x10: xor edx,edx; xor ecx,ecx; div ecx (31 d2 31 c9 f7 f1) -> SIGFPE
    //   +0x20: mov rax, [r8]                   (49 8b 00)           -> read bus_va (SIGBUS)
    //   +0x30: mov eax, 1; int 0x80            (b8 01 00 00 00 cd 80) -> i386 SIGSYS
    //   +0x40: nop; nop; mov eax, 39; syscall  (90 90 b8 27 00 00 00 0f 05) -> TF single-step
    write_region_bytes(mem.base, 0x00, &[0xf4]);
    write_region_bytes(mem.base, 0x10, &[0x31, 0xd2, 0x31, 0xc9, 0xf7, 0xf1]);
    write_region_bytes(mem.base, 0x20, &[0x49, 0x8b, 0x00]);
    write_region_bytes(mem.base, 0x30, &[0xb8, 0x01, 0x00, 0x00, 0x00, 0xcd, 0x80]);
    write_region_bytes(
        mem.base,
        0x40,
        &[0x90, 0x90, 0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05],
    );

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

    // 1. `#GP` (`hlt`) must surface as `Exit::Signal(SIGSEGV, SI_KERNEL, 0)`, NOT `Exit::Fault`.
    let mut regs = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    assert_eq!(
        plat.run(vcpu, space, &mut regs),
        Ok(Exit::Signal(SignalInfo {
            signo: SIGSEGV,
            code: SI_KERNEL,
            addr: 0,
        }))
    );
    assert_eq!(regs.rip, code_va);

    // 2. Non-canonical `rip` -> `Exit::Signal(SIGSEGV, SI_KERNEL, 0)` without crashing stub.
    regs = X86_64::init_user_regs(0x0000_8000_0000_0000, stack_va + PAGE_SIZE);
    assert_eq!(
        plat.run(vcpu, space, &mut regs),
        Ok(Exit::Signal(SignalInfo {
            signo: SIGSEGV,
            code: SI_KERNEL,
            addr: 0,
        }))
    );

    // 3. `rip` inside `stub_reserved` -> `Exit::Fault(Access::EXEC)` without entering stub.
    let bad_stub_rip = X86_64_LAYOUT.stub_reserved.start + 0x1000;
    regs = X86_64::init_user_regs(bad_stub_rip, stack_va + PAGE_SIZE);
    assert_eq!(
        plat.run(vcpu, space, &mut regs),
        Ok(Exit::Fault {
            addr: bad_stub_rip,
            access: Access::EXEC,
        })
    );

    // 4. Non-canonical `fs_base` / `gs_base` -> `Err(InvalidArgument)` without crashing stub.
    regs = X86_64::init_user_regs(code_va + 0x40, stack_va + PAGE_SIZE);
    regs.fs_base = 0x0000_8000_0000_0000;
    assert_eq!(
        plat.run(vcpu, space, &mut regs),
        Err(PlatformError::InvalidArgument)
    );
    regs.fs_base = 0;
    regs.gs_base = 0xffff_8000_0000_0000;
    assert_eq!(
        plat.run(vcpu, space, &mut regs),
        Err(PlatformError::InvalidArgument)
    );

    // 5. `SIGFPE` (integer divide by zero).
    regs = X86_64::init_user_regs(code_va + 0x10, stack_va + PAGE_SIZE);
    regs.rax = 42;
    match plat.run(vcpu, space, &mut regs) {
        Ok(Exit::Signal(info)) => assert_eq!(info.signo, SIGFPE),
        other => panic!("expected Exit::Signal(SIGFPE), got {other:?}"),
    }

    // 6. `SIGBUS` (access a file-backed page after truncating the file to 0 bytes).
    let tmp = TempDir::new("sigbus");
    let bus_path = tmp.0.join("trunc.bin");
    fs::write(&bus_path, vec![0xabu8; PAGE_SIZE as usize]).expect("write trunc.bin");
    let bus_src = host
        .register_readonly_file(File::open(&bus_path).expect("open trunc.bin"))
        .expect("register trunc.bin");
    let bus_reg = host
        .map_readonly_private(bus_src, 0, PAGE_SIZE as usize)
        .expect("map trunc.bin");
    map_backing(&plat, space, bus_va, bus_reg.id, 0, PAGE_SIZE, Prot::READ).expect("map bus_va");
    OpenOptions::new()
        .write(true)
        .open(&bus_path)
        .expect("reopen trunc.bin rw")
        .set_len(0)
        .expect("truncate trunc.bin to 0");
    regs = X86_64::init_user_regs(code_va + 0x20, stack_va + PAGE_SIZE);
    regs.r8 = bus_va;
    match plat.run(vcpu, space, &mut regs) {
        Ok(Exit::Signal(info)) => {
            assert_eq!(info.signo, SIGBUS);
            assert_eq!(info.addr, bus_va);
        }
        other => panic!("expected Exit::Signal(SIGBUS), got {other:?}"),
    }

    // 7. `int 0x80` (`AUDIT_ARCH_I386`) must NOT be misclassified as x86-64 `Exit::Syscall`!
    regs = X86_64::init_user_regs(code_va + 0x30, stack_va + PAGE_SIZE);
    match plat.run(vcpu, space, &mut regs) {
        Ok(Exit::Signal(info)) => {
            assert_eq!(info.signo, SIGSYS);
            assert_eq!(info.code, 1 /* SYS_SECCOMP */);
            assert_eq!(regs.orig_rax, u64::MAX);
        }
        other => panic!("expected Exit::Signal(SIGSYS) for int 0x80, got {other:?}"),
    }

    // 8. `eflags::TF` single-stepping traps cleanly on each guest instruction via `rt_sigreturn`.
    regs = X86_64::init_user_regs(code_va + 0x40, stack_va + PAGE_SIZE);
    regs.eflags |= eflags::TF;
    match plat.run(vcpu, space, &mut regs) {
        Ok(Exit::Signal(info)) => {
            assert_eq!(info.signo, SIGTRAP);
            assert_eq!(regs.rip, code_va + 0x41, "TF must step exactly 1 nop");
        }
        other => panic!("expected Exit::Signal(SIGTRAP) on TF step 1, got {other:?}"),
    }
    regs.eflags |= eflags::TF;
    match plat.run(vcpu, space, &mut regs) {
        Ok(Exit::Signal(info)) => {
            assert_eq!(info.signo, SIGTRAP);
            assert_eq!(regs.rip, code_va + 0x42, "TF must step exactly 2nd nop");
        }
        other => panic!("expected Exit::Signal(SIGTRAP) on TF step 2, got {other:?}"),
    }
    regs.eflags &= !eflags::TF;
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(X86_64::syscall_nr(&regs), syscall::SYS_GETPID);

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(bus_reg.id).expect("release bus_reg");
    host.unregister_source(bus_src).expect("unregister bus_src");
    host.release_region(mem.id).expect("release mem");
}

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

#[test]
fn systrap_x86_64_kick_vs_fault_and_syscall_delivery_order() {
    kick_vs_fault_and_syscall_delivery_order(false);
}

/// Part 1 (warden kicks only) with syscall-site patching on: `vcpu_b`'s site is patched.
#[test]
fn systrap_x86_64_kick_vs_fault_and_syscall_delivery_order_patched() {
    kick_vs_fault_and_syscall_delivery_order(true);
}

fn kick_vs_fault_and_syscall_delivery_order(patching: bool) {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    // Part 2 counts externally injected, process-directed `SIGRTMAX` instances, which the
    // kernel queues only while every thread blocks them (the trap path). A patched-mode
    // thread takes them unblocked and latches one kick, so part 2 runs unpatched only.
    let threshold = if patching {
        SeccompTrapConfig::DEFAULT_PATCH_THRESHOLD
    } else {
        0
    };
    let plat = Arc::new(
        SeccompTrapPlatform::with_registry_and_config(
            Arc::clone(&registry),
            SeccompTrapConfig::default().with_patch_threshold(threshold),
        )
        .expect("create SeccompTrapPlatform"),
    );

    let space = plat.new_address_space().expect("new_address_space");
    let vcpu_a = plat
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu A");
    let vcpu_b = plat
        .new_vcpu(&VcpuConfig {
            id: VcpuId(2),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu B");

    let mem = host
        .alloc_backing(2 * PAGE_SIZE as usize)
        .expect("alloc_backing");
    let code_va = 0x00ca_0000u64;
    let stack_va = 0x00cb_0000u64;
    let unmapped_va = 0x00cc_0000u64;

    // Code A (+0x00): brief busy loop (~30 iters) then store to [rdi] (unmapped -> #PF(WRITE))
    //   mov ecx, 32           (b9 20 00 00 00)
    //   dec ecx               (ff c9)
    //   jnz -4                (75 fc)
    //   mov dword ptr [rdi], 1 (c7 07 01 00 00 00)
    //   mov eax, 39           (b8 27 00 00 00)
    //   syscall               (0f 05)
    #[rustfmt::skip]
    let fault_code: &[u8] = &[
        0xb9, 0x20, 0x00, 0x00, 0x00,
        0xff, 0xc9,
        0x75, 0xfc,
        0xc7, 0x07, 0x01, 0x00, 0x00, 0x00,
        0xb8, 0x27, 0x00, 0x00, 0x00,
        0x0f, 0x05,
    ];
    write_region_bytes(mem.base, 0, fault_code);

    // Code B (+0x40): pure syscall (`SYS_GETPID = 39`) for `vcpu_b`.
    #[rustfmt::skip]
    let sys_code: &[u8] = &[
        0xb8, 0x27, 0x00, 0x00, 0x00,
        0x0f, 0x05,
    ];
    write_region_bytes(mem.base, 0x40, sys_code);

    map_backing(
        plat.as_ref(),
        space,
        code_va,
        mem.id,
        0,
        PAGE_SIZE,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    map_backing(
        plat.as_ref(),
        space,
        stack_va,
        mem.id,
        PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack");

    // 1. Hammer `kick(vcpu_a)` concurrently from a kicker thread while `vcpu_a` executes
    //    faulting writes (`#PF(WRITE)`) and `vcpu_b` runs clean syscalls on the SAME space.
    //    Pace the kicker lightly so `vcpu_a` enters guest execution and hits BOTH synchronous
    //    `#PF` faults and in-flight `KICK_SIG = 64` kicks deterministically under debug,
    //    release, and CI VMs.
    let stop = Arc::new(AtomicBool::new(false));
    let pause_kicker = Arc::new(AtomicBool::new(false));
    let start_bar = Arc::new(Barrier::new(2));
    let kicker = {
        let plat = Arc::clone(&plat);
        let stop = Arc::clone(&stop);
        let pause = Arc::clone(&pause_kicker);
        let bar = Arc::clone(&start_bar);
        std::thread::spawn(move || {
            bar.wait();
            let mut n = 0u32;
            while !stop.load(Ordering::Relaxed) {
                if pause.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
                let _ = plat.kick(vcpu_a);
                n = n.wrapping_add(1);
                if n.is_multiple_of(8) {
                    std::thread::sleep(Duration::from_micros(50));
                } else {
                    for _ in 0..256 {
                        core::hint::spin_loop();
                    }
                }
            }
        })
    };

    start_bar.wait();
    let mut fault_count = 0usize;
    let mut kick_count = 0usize;
    let mut kick_streak = 0usize;
    let deadline = Instant::now() + Duration::from_secs(5);
    for iter in 0..2_000 {
        let mut regs_a = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE);
        regs_a.rdi = unmapped_va;
        match plat.run(vcpu_a, space, &mut regs_a).expect("run vcpu_a") {
            Exit::Fault { addr, access } => {
                assert_eq!(addr, unmapped_va);
                assert_eq!(access, Access::WRITE);
                assert_eq!(regs_a.rip, code_va + 9);
                fault_count += 1;
                kick_streak = 0;
                pause_kicker.store(false, Ordering::Release);
            }
            Exit::Kicked => {
                kick_count += 1;
                kick_streak += 1;
                if kick_streak >= 8 {
                    pause_kicker.store(true, Ordering::Release);
                }
            }
            other => panic!("unexpected exit for vcpu_a under concurrent kick: {other:?}"),
        }

        // `vcpu_b` on the SAME space is NEVER kicked; any leaked KICK_SIG would fail here!
        let mut regs_b = X86_64::init_user_regs(code_va + 0x40, stack_va + PAGE_SIZE);
        assert_eq!(
            plat.run(vcpu_b, space, &mut regs_b),
            Ok(Exit::Syscall),
            "stale KICK_SIG from vcpu_a must NEVER leak to vcpu_b on the same space"
        );
        assert_eq!(X86_64::syscall_nr(&regs_b), syscall::SYS_GETPID);

        if iter >= 200 && fault_count >= 20 && kick_count >= 10 {
            break;
        }
        if Instant::now() >= deadline {
            break;
        }
    }

    stop.store(true, Ordering::Relaxed);
    kicker.join().expect("join kicker");
    assert!(
        fault_count > 0,
        "expected at least one synchronous #PF exit during concurrent kick hammer"
    );
    assert!(
        kick_count > 0,
        "expected at least one Exit::Kicked during concurrent kick hammer"
    );
    if patching {
        let st = plat.debug_usertrap_stats(space).expect("stats");
        if st.patched_sites > 0 {
            assert!(st.patched_exits > 0, "{st:?}");
        }
        plat.destroy_vcpu(vcpu_a).expect("destroy vcpu_a");
        plat.destroy_vcpu(vcpu_b).expect("destroy vcpu_b");
        plat.destroy_address_space(space)
            .expect("destroy_address_space");
        host.release_region(mem.id).expect("release mem");
        return;
    }

    // 2. Verify Linux queues multiple `SIGRTMAX (64)` instances without coalescing,
    //    AND verify `.Lst_cmd_drain_kick_loop` (`rpc_drain_kick_locked`) drains ALL queued
    //    `SIGRTMAX (64)` instances when a synchronous fault wins over concurrent kicks!
    let stub_pid = plat.stub_pid(space).expect("stub pid");
    // Consume any pre-latched pending kick left over on vcpu_a from Part 1.
    let mut drain_regs = X86_64::init_user_regs(code_va + 0x40, stack_va + PAGE_SIZE);
    let _ = plat.run(vcpu_a, space, &mut drain_regs);

    // (2a) Non-coalescing check: enqueue 3 external `SIGRTMAX (64)` signals directly on
    //      the stub while parked (without `plat.kick`), confirming Linux queues all 3.
    // SAFETY: `stub_pid` is our live unreaped stub process; signal 64 is `KICK_SIG`.
    unsafe {
        assert_eq!(kill(stub_pid, 64), 0);
        assert_eq!(kill(stub_pid, 64), 0);
        assert_eq!(kill(stub_pid, 64), 0);
    }
    let mut external_kicks = 0usize;
    for _ in 0..10 {
        let mut r = X86_64::init_user_regs(code_va + 0x40, stack_va + PAGE_SIZE);
        match plat.run(vcpu_a, space, &mut r).expect("run vcpu_a") {
            Exit::Kicked => external_kicks += 1,
            Exit::Syscall => break,
            other => panic!("unexpected exit draining injected RT signals: {other:?}"),
        }
    }
    assert_eq!(
        external_kicks, 3,
        "Linux queues all 3 injected SIGRTMAX (64) instances without coalescing"
    );

    // (2b) Multi-RT-kick drain check: hammer BOTH `plat.kick(vcpu_a)` AND an extra direct
    //      `kill(stub_pid, 64)` concurrently while `vcpu_a` hits synchronous `#PF` faults.
    //      Whenever `#PF` wins over the queued `KICK_SIG`s, `rpc_drain_kick_locked` runs
    //      `.Lst_cmd_drain_kick_loop` until `-EAGAIN` — verifying `vcpu_b` STILL never
    //      receives a leaked `Exit::Kicked` even when >1 RT signal was queued!
    let stop2 = Arc::new(AtomicBool::new(false));
    let pause2 = Arc::new(AtomicBool::new(false));
    let bar2 = Arc::new(Barrier::new(2));
    let rt_kicker = {
        let plat = Arc::clone(&plat);
        let stop2 = Arc::clone(&stop2);
        let pause2 = Arc::clone(&pause2);
        let bar2 = Arc::clone(&bar2);
        std::thread::spawn(move || {
            bar2.wait();
            while !stop2.load(Ordering::Relaxed) {
                if pause2.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
                let _ = plat.kick(vcpu_a);
                // SAFETY: `stub_pid` stays alive until `rt_kicker.join()` completes below.
                unsafe {
                    let _ = kill(stub_pid, 64);
                }
                std::thread::sleep(Duration::from_micros(40));
            }
        })
    };
    bar2.wait();
    let mut multi_fault_drains = 0usize;
    let mut kick_streak2 = 0usize;
    let deadline2 = Instant::now() + Duration::from_secs(3);
    for iter in 0..1_000 {
        let mut regs_a = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE);
        regs_a.rdi = unmapped_va;
        match plat.run(vcpu_a, space, &mut regs_a).expect("run vcpu_a") {
            Exit::Fault { addr, access } => {
                assert_eq!(addr, unmapped_va);
                assert_eq!(access, Access::WRITE);
                multi_fault_drains += 1;
                kick_streak2 = 0;
                pause2.store(false, Ordering::Release);
            }
            Exit::Kicked => {
                kick_streak2 += 1;
                if kick_streak2 >= 8 {
                    pause2.store(true, Ordering::Release);
                }
            }
            other => panic!("unexpected exit in multi-RT-kick drain test: {other:?}"),
        }
        // Only check `vcpu_b` after the kicker stops or while no external unlatched kill races:
        // stop after enough fault drains and assert zero residual queued signals below.
        if iter >= 100 && multi_fault_drains >= 15 {
            break;
        }
        if Instant::now() >= deadline2 {
            break;
        }
    }
    stop2.store(true, Ordering::Relaxed);
    rt_kicker.join().expect("join rt_kicker");
    assert!(
        multi_fault_drains > 0,
        "expected synchronous #PF exits under multi-RT-kick load"
    );

    // Drain any final in-flight external signal queued by `rt_kicker` right before join via
    // one `plat.kick(vcpu_a)` + `#PF` fault (or clean drain), then confirm `vcpu_b` sees Syscall.
    let mut r_clean = X86_64::init_user_regs(code_va, stack_va + PAGE_SIZE);
    r_clean.rdi = unmapped_va;
    let _ = plat.kick(vcpu_a);
    let _ = plat.run(vcpu_a, space, &mut r_clean);
    let mut r_clean2 = X86_64::init_user_regs(code_va + 0x40, stack_va + PAGE_SIZE);
    for _ in 0..256 {
        if matches!(plat.run(vcpu_a, space, &mut r_clean2), Ok(Exit::Syscall)) {
            break;
        }
    }
    let mut regs_b = X86_64::init_user_regs(code_va + 0x40, stack_va + PAGE_SIZE);
    assert_eq!(plat.run(vcpu_b, space, &mut regs_b), Ok(Exit::Syscall));

    plat.destroy_vcpu(vcpu_a).expect("destroy vcpu_a");
    plat.destroy_vcpu(vcpu_b).expect("destroy vcpu_b");
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(mem.id).expect("release mem");
}

// ---------------------------------------------------------------------------
// Multi-vCPU, cross-thread behaviour. Written against `Platform` so the same
// checks run on `SeccompTrapPlatform`, `PtracePlatform` and `KvmPlatform`. Every
// vCPU is created, run and destroyed on its own OS thread (ptrace pins vCPUs).
// ---------------------------------------------------------------------------

mod mt {
    use std::sync::Arc;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use rvisor_kernel_arch::Arch;
    use rvisor_kernel_arch::Regs;
    use rvisor_kernel_arch::x86_64::{PAGE_SIZE, X86_64};
    use rvisor_kernel_core::{
        Access, Exit, GuestRange, Host, Platform, PlatformError, Prot, RegionId, SpaceId,
        VcpuConfig, VcpuId,
    };
    use rvisor_kernel_platform::LinuxHost;

    use super::{map_backing, read_region_u64, write_region_bytes, write_region_u64};

    pub const CODE_VA: u64 = 0x00d0_0000;
    pub const DATA_VA: u64 = 0x00d1_0000;
    pub const PROBE_VA: u64 = 0x00d2_0000;
    pub const EXTRA_VA: u64 = 0x00d3_0000;
    const STACK_TOP: u64 = 0x00d4_0000;
    const RETURN_TIMEOUT: Duration = Duration::from_secs(10);

    /// `mov qword [rdi], 1; .w: pause; cmp qword [rdi], 2; jne .w; mov eax, 39; syscall`
    pub const HANDSHAKE_A: u64 = 0x000;
    /// `.w: pause; cmp qword [rdi], 1; jne .w; mov qword [rdi], 2; mov eax, 39; syscall`
    pub const HANDSHAKE_B: u64 = 0x040;
    /// `.l: inc qword [rdi]; jmp .l`
    pub const SPIN_COUNT: u64 = 0x080;
    /// `.l: mov rax, [rsi]; inc qword [rdi]; jmp .l`
    pub const READ_PROBE: u64 = 0x0c0;
    /// `.l: mov [rsi], rax; inc qword [rdi]; jmp .l`
    pub const WRITE_PROBE: u64 = 0x100;
    /// `mov eax, 39; syscall`
    pub const GETPID: u64 = 0x180;
    /// `mov rbx, [rdi]; mov eax, 39; syscall`
    pub const READ_ONE: u64 = 0x1c0;
    /// Forges MM completions: `.l: mov eax, [rdi]; mov rdx, [rdi + 0x18];
    /// mov [rsi + 0x50], rdx; mov [rsi + 0x40], eax; jmp .l` with rdi = RO MM page and
    /// rsi = process-wide page (ack hint at +0x40, result at +0x50).
    pub const FORGER: u64 = 0x200;

    #[rustfmt::skip]
    const CODE: &[(u64, &[u8])] = &[
        (HANDSHAKE_A, &[
            0x48, 0xc7, 0x07, 0x01, 0x00, 0x00, 0x00,
            0xf3, 0x90,
            0x48, 0x83, 0x3f, 0x02,
            0x75, 0xf8,
            0xb8, 0x27, 0x00, 0x00, 0x00,
            0x0f, 0x05,
        ]),
        (HANDSHAKE_B, &[
            0xf3, 0x90,
            0x48, 0x83, 0x3f, 0x01,
            0x75, 0xf8,
            0x48, 0xc7, 0x07, 0x02, 0x00, 0x00, 0x00,
            0xb8, 0x27, 0x00, 0x00, 0x00,
            0x0f, 0x05,
        ]),
        (SPIN_COUNT, &[0x48, 0xff, 0x07, 0xeb, 0xfb]),
        (READ_PROBE, &[0x48, 0x8b, 0x06, 0x48, 0xff, 0x07, 0xeb, 0xf8]),
        (WRITE_PROBE, &[0x48, 0x89, 0x06, 0x48, 0xff, 0x07, 0xeb, 0xf8]),
        (GETPID, &[0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05]),
        (READ_ONE, &[0x48, 0x8b, 0x1f, 0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05]),
        (FORGER, &[
            0x8b, 0x07,
            0x48, 0x8b, 0x57, 0x18,
            0x48, 0x89, 0x56, 0x50,
            0x89, 0x46, 0x40,
            0xeb, 0xf1,
        ]),
    ];

    /// One space with code at `CODE_VA` (RX), data at `DATA_VA` (RW), a probe page at
    /// `PROBE_VA` (RW) and a spare page for MM ops (backing page 3, unmapped).
    pub struct Env<P: Platform + 'static> {
        pub plat: Arc<P>,
        pub host: LinuxHost,
        pub space: SpaceId,
        pub base: usize,
        pub region: RegionId,
        destroyed: bool,
    }

    impl<P: Platform + 'static> Env<P> {
        pub fn new(plat: Arc<P>) -> Self {
            let host = LinuxHost::new();
            let mem = host
                .alloc_backing(4 * PAGE_SIZE as usize)
                .expect("alloc_backing");
            for &(off, bytes) in CODE {
                write_region_bytes(mem.base, off as usize, bytes);
            }
            let space = plat.new_address_space().expect("new_address_space");
            let rw = Prot::READ.union(Prot::WRITE);
            map_backing(
                plat.as_ref(),
                space,
                CODE_VA,
                mem.id,
                0,
                PAGE_SIZE,
                Prot::READ.union(Prot::EXEC),
            )
            .expect("map code");
            map_backing(
                plat.as_ref(),
                space,
                DATA_VA,
                mem.id,
                PAGE_SIZE,
                PAGE_SIZE,
                rw,
            )
            .expect("map data");
            map_backing(
                plat.as_ref(),
                space,
                PROBE_VA,
                mem.id,
                2 * PAGE_SIZE,
                PAGE_SIZE,
                rw,
            )
            .expect("map probe");
            Self {
                plat,
                host,
                space,
                base: mem.base,
                region: mem.id,
                destroyed: false,
            }
        }

        pub fn data(&self, off: u64) -> u64 {
            read_region_u64(self.base, (PAGE_SIZE + off) as usize)
        }

        pub fn set_data(&self, off: u64, val: u64) {
            write_region_u64(self.base, (PAGE_SIZE + off) as usize, val);
        }

        pub fn regs(&self, entry: u64) -> Regs {
            X86_64::init_user_regs(CODE_VA + entry, STACK_TOP)
        }

        /// Start a vCPU on a fresh OS thread running `regs` once.
        pub fn start(&self, regs: Regs) -> Running {
            let (id_tx, id_rx) = mpsc::channel();
            let (tx, rx) = mpsc::channel();
            let plat = Arc::clone(&self.plat);
            let space = self.space;
            std::thread::spawn(move || {
                let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
                id_tx.send(vcpu).expect("send vcpu id");
                let mut r = regs;
                let res = plat.run(vcpu, space, &mut r);
                let _ = plat.destroy_vcpu(vcpu);
                let _ = tx.send((res, r));
            });
            Running {
                vcpu: id_rx.recv().expect("vcpu id"),
                rx,
            }
        }

        /// Wait until data counter `off` advances, proving its vCPU executes guest code.
        pub fn wait_advancing(&self, off: u64) {
            let start = self.data(off);
            let t0 = Instant::now();
            while self.data(off) == start {
                assert!(
                    t0.elapsed() < RETURN_TIMEOUT,
                    "counter +{off:#x} never advanced"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
        }

        pub fn destroy_space(&mut self) -> Result<(), PlatformError> {
            self.destroyed = true;
            self.plat.destroy_address_space(self.space)
        }
    }

    impl<P: Platform + 'static> Drop for Env<P> {
        fn drop(&mut self) {
            if !self.destroyed {
                let _ = self.plat.destroy_address_space(self.space);
            }
            let _ = self.host.release_region(self.region);
        }
    }

    pub struct Running {
        pub vcpu: VcpuId,
        rx: mpsc::Receiver<(Result<Exit, PlatformError>, Regs)>,
    }

    impl Running {
        pub fn wait(&self) -> (Result<Exit, PlatformError>, Regs) {
            self.rx
                .recv_timeout(RETURN_TIMEOUT)
                .expect("vCPU run did not return in time")
        }

        pub fn still_running(&self) -> bool {
            matches!(self.rx.try_recv(), Err(mpsc::TryRecvError::Empty))
        }

        pub fn kick_and_wait<P: Platform>(&self, plat: &P) -> Result<Exit, PlatformError> {
            plat.kick(self.vcpu).expect("kick");
            self.wait().0
        }
    }

    pub fn concurrent_handshake<P: Platform + 'static>(plat: Arc<P>) {
        let env = Env::new(plat);
        for round in 0..20 {
            env.set_data(0, 0);
            let mut ra = env.regs(HANDSHAKE_A);
            let mut rb = env.regs(HANDSHAKE_B);
            ra.rdi = DATA_VA;
            rb.rdi = DATA_VA;
            let b = env.start(rb);
            let a = env.start(ra);
            let (exit_a, _) = a.wait();
            let (exit_b, _) = b.wait();
            assert_eq!(exit_a, Ok(Exit::Syscall), "round {round}: vCPU A");
            assert_eq!(exit_b, Ok(Exit::Syscall), "round {round}: vCPU B");
            assert_eq!(
                env.data(0),
                2,
                "round {round}: both vCPUs ran guest code at once"
            );
        }
    }

    pub fn mm_ops_while_vcpu_spins<P: Platform + 'static>(plat: Arc<P>, bound: Duration) {
        let env = Env::new(plat);
        let mut r = env.regs(SPIN_COUNT);
        r.rdi = DATA_VA + 0x80;
        let spinner = env.start(r);
        env.wait_advancing(0x80);
        let range = GuestRange::new(EXTRA_VA, PAGE_SIZE);
        let mut worst = Duration::ZERO;
        for _ in 0..50 {
            let t0 = Instant::now();
            map_backing(
                env.plat.as_ref(),
                env.space,
                EXTRA_VA,
                env.region,
                3 * PAGE_SIZE,
                PAGE_SIZE,
                Prot::READ.union(Prot::WRITE),
            )
            .expect("map while spinning");
            env.plat
                .protect(env.space, range, Prot::READ)
                .expect("protect while spinning");
            env.plat
                .unmap(env.space, range)
                .expect("unmap while spinning");
            worst = worst.max(t0.elapsed());
        }
        assert!(
            spinner.still_running(),
            "spinner must not have been stopped by MM ops"
        );
        env.wait_advancing(0x80);
        assert!(
            worst < bound,
            "map+protect+unmap took {worst:?} while a vCPU spun"
        );
        assert_eq!(spinner.kick_and_wait(env.plat.as_ref()), Ok(Exit::Kicked));
    }

    /// Start `entry` with rsi = `PROBE_VA` and a counter at data `+off`, wait until it runs,
    /// apply `revoke`, and require a fault on the probe page with at most one more access.
    pub fn revoke_running<P: Platform + 'static>(
        env: &Env<P>,
        entry: u64,
        off: u64,
        access: Access,
        revoke: impl FnOnce(),
    ) {
        let mut r = env.regs(entry);
        r.rdi = DATA_VA + off;
        r.rsi = PROBE_VA;
        let probe = env.start(r);
        env.wait_advancing(off);
        revoke();
        let after = env.data(off);
        let (exit, _) = probe.wait();
        let expected = if env.plat.caps().precise_fault_access {
            access
        } else {
            Access::UNKNOWN
        };
        assert_eq!(
            exit,
            Ok(Exit::Fault {
                addr: PROBE_VA,
                access: expected
            })
        );
        assert!(
            env.data(off) <= after + 1,
            "vCPU kept accessing the old mapping after the revoke returned"
        );
    }

    pub fn protect_unmap_revoke_running_vcpu<P: Platform + 'static>(plat: Arc<P>) {
        let env = Env::new(plat);
        let probe = GuestRange::new(PROBE_VA, PAGE_SIZE);
        let rw = Prot::READ.union(Prot::WRITE);
        let remap = || {
            map_backing(
                env.plat.as_ref(),
                env.space,
                PROBE_VA,
                env.region,
                2 * PAGE_SIZE,
                PAGE_SIZE,
                rw,
            )
            .expect("remap probe")
        };
        revoke_running(&env, READ_PROBE, 0x100, Access::READ, || {
            env.plat
                .protect(env.space, probe, Prot::NONE)
                .expect("protect NONE")
        });
        env.plat
            .protect(env.space, probe, rw)
            .expect("restore probe");
        revoke_running(&env, WRITE_PROBE, 0x108, Access::WRITE, || {
            env.plat
                .protect(env.space, probe, Prot::READ)
                .expect("protect READ")
        });
        env.plat
            .protect(env.space, probe, rw)
            .expect("restore probe");
        revoke_running(&env, READ_PROBE, 0x110, Access::READ, || {
            env.plat.unmap(env.space, probe).expect("unmap")
        });
        remap();
        revoke_running(&env, WRITE_PROBE, 0x118, Access::WRITE, || {
            env.plat.unmap(env.space, probe).expect("unmap")
        });
    }

    pub fn kick_targets_only_its_vcpu<P: Platform + 'static>(plat: Arc<P>) {
        let env = Env::new(plat);
        for round in 0..3 {
            let mut ra = env.regs(SPIN_COUNT);
            let mut rb = env.regs(SPIN_COUNT);
            ra.rdi = DATA_VA + 0x140;
            rb.rdi = DATA_VA + 0x148;
            let a = env.start(ra);
            let b = env.start(rb);
            env.wait_advancing(0x140);
            env.wait_advancing(0x148);
            assert_eq!(
                a.kick_and_wait(env.plat.as_ref()),
                Ok(Exit::Kicked),
                "round {round}"
            );
            assert!(b.still_running(), "round {round}: kick(A) must not stop B");
            env.wait_advancing(0x148);
            assert_eq!(
                b.kick_and_wait(env.plat.as_ref()),
                Ok(Exit::Kicked),
                "round {round}"
            );
        }
    }

    pub fn destroy_vcpu_while_another_runs<P: Platform + 'static>(plat: Arc<P>) {
        let env = Env::new(plat);
        let mut ra = env.regs(SPIN_COUNT);
        ra.rdi = DATA_VA + 0x180;
        let a = env.start(ra);
        env.wait_advancing(0x180);
        for _ in 0..5 {
            // `start` destroys B's vCPU right after its run returns, while A keeps running.
            let b = env.start(env.regs(GETPID));
            assert_eq!(b.wait().0, Ok(Exit::Syscall));
            let idle = env.plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
            env.plat.destroy_vcpu(idle).expect("destroy never-run vCPU");
        }
        assert!(a.still_running());
        env.wait_advancing(0x180);
        assert_eq!(a.kick_and_wait(env.plat.as_ref()), Ok(Exit::Kicked));
    }

    pub fn destroy_space_with_live_vcpus<P: Platform + 'static>(plat: Arc<P>) {
        let mut env = Env::new(plat);
        let mut ra = env.regs(SPIN_COUNT);
        let mut rb = env.regs(SPIN_COUNT);
        ra.rdi = DATA_VA + 0x1c0;
        rb.rdi = DATA_VA + 0x1c8;
        let a = env.start(ra);
        let b = env.start(rb);
        env.wait_advancing(0x1c0);
        env.wait_advancing(0x1c8);
        let t0 = Instant::now();
        env.destroy_space()
            .expect("destroy_address_space with live vCPUs");
        let (ea, _) = a.wait();
        let (eb, _) = b.wait();
        assert!(
            ea.is_err(),
            "run on a destroyed space must fail, got {ea:?}"
        );
        assert!(
            eb.is_err(),
            "run on a destroyed space must fail, got {eb:?}"
        );
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "teardown took {:?}",
            t0.elapsed()
        );
    }
}

fn kvm_or_skip() -> Option<Arc<rvisor_kernel_platform::KvmPlatform>> {
    match rvisor_kernel_platform::KvmPlatform::new() {
        Ok(k) => Some(Arc::new(k)),
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping: /dev/kvm unavailable");
            None
        }
        Err(e) => panic!("KvmPlatform::new: {e:?}"),
    }
}

fn systrap_mt() -> Arc<SeccompTrapPlatform> {
    Arc::new(SeccompTrapPlatform::new().expect("SeccompTrapPlatform::new"))
}

fn ptrace_mt() -> Arc<rvisor_kernel_platform::PtracePlatform> {
    Arc::new(rvisor_kernel_platform::PtracePlatform::new().expect("PtracePlatform::new"))
}

#[test]
fn systrap_x86_64_mt_vcpus_of_one_space_run_concurrently() {
    mt::concurrent_handshake(systrap_mt());
}

#[test]
fn systrap_x86_64_mt_mm_ops_complete_while_a_vcpu_spins() {
    mt::mm_ops_while_vcpu_spins(systrap_mt(), Duration::from_secs(1));
}

#[test]
fn systrap_x86_64_mt_protect_and_unmap_revoke_a_running_vcpu() {
    mt::protect_unmap_revoke_running_vcpu(systrap_mt());
}

#[test]
fn systrap_x86_64_mt_kick_targets_only_its_vcpu() {
    mt::kick_targets_only_its_vcpu(systrap_mt());
}

#[test]
fn systrap_x86_64_mt_destroy_vcpu_while_another_runs() {
    mt::destroy_vcpu_while_another_runs(systrap_mt());
}

#[test]
fn systrap_x86_64_mt_destroy_address_space_with_live_vcpus() {
    mt::destroy_space_with_live_vcpus(systrap_mt());
}

/// What a `vfork` child that calls `execve` does to its parent's stub: its vCPU runs in the
/// parent's space, gets a new FP image, runs in another space and is destroyed.
#[test]
fn systrap_x86_64_vcpu_that_leaves_a_space_releases_its_thread_there() {
    let plat = systrap_mt();
    let parent = mt::Env::new(Arc::clone(&plat));
    let image = mt::Env::new(Arc::clone(&plat));
    for _ in 0..4 {
        let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
        let mut fp = vec![0u8; FP_BUF];
        plat.get_fp_state(vcpu, &mut fp).expect("get_fp_state");
        plat.set_fp_state(vcpu, &fp).expect("set_fp_state");
        let mut r = parent.regs(mt::GETPID);
        assert_eq!(plat.run(vcpu, parent.space, &mut r), Ok(Exit::Syscall));
        plat.set_fp_state(vcpu, &fp)
            .expect("set_fp_state at execve");
        let mut r = image.regs(mt::GETPID);
        assert_eq!(plat.run(vcpu, image.space, &mut r), Ok(Exit::Syscall));
        plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    }
    let threads = plat.debug_vcpu_threads(parent.space);
    assert_eq!(
        threads.len(),
        1,
        "sequential children reuse one thread of the parent's stub: {threads:?}"
    );
}

/// One MM thread plus one vCPU thread per concurrently running vCPU, tids taken from the
/// kernel, every thread under seccomp (the MM thread with one filter, vCPU threads with
/// the inherited MM-thread filter plus their own), and idle threads reused.
#[test]
fn systrap_x86_64_mt_per_thread_tids_filters_and_reuse() {
    let plat = systrap_mt();
    let env = mt::Env::new(Arc::clone(&plat));
    let mut r = env.regs(mt::SPIN_COUNT);
    r.rdi = mt::DATA_VA + 0x200;
    let spinner = env.start(r);
    env.wait_advancing(0x200);
    for _ in 0..3 {
        assert_eq!(env.start(env.regs(mt::GETPID)).wait().0, Ok(Exit::Syscall));
    }

    let threads = plat.debug_vcpu_threads(env.space);
    assert_eq!(
        threads.iter().map(|&(s, _)| s).collect::<Vec<_>>(),
        [0, 1],
        "the spinner holds slot 0; sequential runs beside it reuse slot 1"
    );
    let pid = plat.stub_pid(env.space).expect("stub pid");
    let mut tasks: Vec<i32> = fs::read_dir(format!("/proc/{pid}/task"))
        .expect("tasks")
        .map(|e| e.unwrap().file_name().to_str().unwrap().parse().unwrap())
        .collect();
    tasks.sort_unstable();
    let mut expected: Vec<i32> = threads.iter().map(|&(_, t)| t).chain([pid]).collect();
    expected.sort_unstable();
    assert_eq!(
        tasks, expected,
        "MM thread + one thread per slot, tids from the kernel"
    );
    let slot0_tid = threads
        .iter()
        .find(|&&(slot, _)| slot == 0)
        .map(|&(_, tid)| tid);
    for tid in tasks {
        let status = fs::read_to_string(format!("/proc/{pid}/task/{tid}/status")).expect("status");
        assert!(
            status.lines().any(|l| l.trim() == "Seccomp:\t2"),
            "thread {tid} must run under a seccomp filter"
        );
        let filters = status
            .lines()
            .find_map(|l| l.strip_prefix("Seccomp_filters:"))
            .map(|v| v.trim().parse::<u32>().unwrap());
        if let Some(n) = filters {
            let expected = if tid == pid || Some(tid) == slot0_tid {
                1
            } else {
                2
            };
            assert_eq!(n, expected, "thread {tid} filter count");
        }
    }
    assert_eq!(spinner.kick_and_wait(plat.as_ref()), Ok(Exit::Kicked));
}

#[test]
fn ptrace_x86_64_mt_vcpus_of_one_space_run_concurrently() {
    mt::concurrent_handshake(ptrace_mt());
}

#[test]
fn ptrace_x86_64_mt_mm_ops_complete_while_a_vcpu_spins() {
    mt::mm_ops_while_vcpu_spins(ptrace_mt(), Duration::from_secs(5));
}

#[test]
fn ptrace_x86_64_mt_protect_and_unmap_revoke_a_running_vcpu() {
    mt::protect_unmap_revoke_running_vcpu(ptrace_mt());
}

#[test]
fn ptrace_x86_64_mt_kick_targets_only_its_vcpu() {
    mt::kick_targets_only_its_vcpu(ptrace_mt());
}

#[test]
fn ptrace_x86_64_mt_destroy_vcpu_while_another_runs() {
    mt::destroy_vcpu_while_another_runs(ptrace_mt());
}

#[test]
fn ptrace_x86_64_mt_destroy_address_space_with_live_vcpus() {
    mt::destroy_space_with_live_vcpus(ptrace_mt());
}

#[test]
fn kvm_x86_64_mt_vcpus_of_one_space_run_concurrently() {
    if let Some(k) = kvm_or_skip() {
        mt::concurrent_handshake(k);
    }
}

#[test]
fn kvm_x86_64_mt_mm_ops_complete_while_a_vcpu_spins() {
    if let Some(k) = kvm_or_skip() {
        mt::mm_ops_while_vcpu_spins(k, Duration::from_secs(5));
    }
}

#[test]
fn kvm_x86_64_mt_protect_and_unmap_revoke_a_running_vcpu() {
    if let Some(k) = kvm_or_skip() {
        mt::protect_unmap_revoke_running_vcpu(k);
    }
}

#[test]
fn kvm_x86_64_mt_kick_targets_only_its_vcpu() {
    if let Some(k) = kvm_or_skip() {
        mt::kick_targets_only_its_vcpu(k);
    }
}

#[test]
fn kvm_x86_64_mt_destroy_vcpu_while_another_runs() {
    if let Some(k) = kvm_or_skip() {
        mt::destroy_vcpu_while_another_runs(k);
    }
}

#[test]
fn kvm_x86_64_mt_destroy_address_space_with_live_vcpus() {
    if let Some(k) = kvm_or_skip() {
        mt::destroy_space_with_live_vcpus(k);
    }
}

/// The stub caches backing fds across `map` calls. A released backing must never be
/// served again (even when the warden reuses its fd number), and the stub's fd table
/// stays bounded.
#[test]
fn systrap_x86_64_map_fd_cache_is_never_stale_and_bounded() {
    let host = LinuxHost::new();
    let plat = SeccompTrapPlatform::new().expect("SeccompTrapPlatform::new");
    let space = plat.new_address_space().expect("new_address_space");
    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let code = host.alloc_backing(PAGE_SIZE as usize).expect("code");
    // mov rax, [rdi]; mov eax, 39; syscall  (loaded value comes back in rbx)
    write_region_bytes(
        code.base,
        0,
        &[0x48, 0x8b, 0x1f, 0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05],
    );
    let code_va = 0x00e0_0000u64;
    let data_va = 0x00e1_0000u64;
    map_backing(
        &plat,
        space,
        code_va,
        code.id,
        0,
        PAGE_SIZE,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");

    let pid = plat.stub_pid(space).expect("pid");
    for round in 0..100u64 {
        let data = host.alloc_backing(PAGE_SIZE as usize).expect("data");
        write_region_u64(data.base, 0, 0x5eed_0000 + round);
        map_backing(&plat, space, data_va, data.id, 0, PAGE_SIZE, Prot::READ).expect("map data");
        let mut regs = X86_64::init_user_regs(code_va, 0x00e2_0000);
        regs.rdi = data_va;
        assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        assert_eq!(
            regs.rbx,
            0x5eed_0000 + round,
            "round {round}: guest saw a stale backing"
        );
        plat.unmap(space, GuestRange::new(data_va, PAGE_SIZE))
            .expect("unmap");
        host.release_region(data.id).expect("release");
    }
    let fds = fs::read_dir(format!("/proc/{pid}/fd"))
        .expect("stub fds")
        .count();
    assert!(fds <= 66, "stub fd table must stay bounded, has {fds} fds");

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(code.id).expect("release code");
}

/// Syscall-site patching (`usertrap`): hot `mov $nr, %eax; syscall` sites become a jump
/// to stub code that skips `SIGSYS` + `rt_sigreturn`, invisibly to `Platform` callers.
mod ut {
    use super::*;
    use rvisor_kernel_core::HostRegion;

    pub const CODE_VA: u64 = 0x0100_0000;
    pub const STACK_VA: u64 = 0x0101_0000;
    pub const DATA_VA: u64 = 0x0102_0000;
    pub const THRESHOLD: u32 = SeccompTrapConfig::DEFAULT_PATCH_THRESHOLD;

    /// `L: mov eax, 39; syscall; jmp L`
    pub const LOOP: u64 = 0x000;
    /// `mov eax, 102; jmp LOOP + 5` (into the old `syscall` of the patched site)
    pub const JUMP5: u64 = 0x040;
    /// `mov eax, 39; syscall; hlt`
    pub const SITE: u64 = 0x080;
    /// `pushfq; or qword [rsp], TF; popfq; mov eax, 39; syscall; hlt`
    pub const TF_POPF: u64 = 0x0c0;
    pub const TF_SITE: u64 = 0x0cb;
    /// `movq rbx, xmm0; mov eax, 15; syscall; hlt` (signal handler ending in rt_sigreturn)
    pub const HANDLER: u64 = 0x100;
    /// `L: wrgsbase rdi; mov eax, 39; syscall; jmp L`
    pub const WRGS: u64 = 0x140;
    /// `mov eax, 39; syscall; jmp $`
    pub const SPIN: u64 = 0x180;

    pub fn code_page() -> Vec<u8> {
        let mut c = vec![0xccu8; PAGE_SIZE as usize];
        let mut put =
            |off: u64, b: &[u8]| c[off as usize..off as usize + b.len()].copy_from_slice(b);
        put(LOOP, &[0xb8, 0x27, 0, 0, 0, 0x0f, 0x05, 0xeb, 0xf7]);
        let rel = (LOOP + 5).wrapping_sub(JUMP5 + 10) as u32;
        put(JUMP5, &[0xb8, 0x66, 0, 0, 0, 0xe9]);
        put(JUMP5 + 6, &rel.to_le_bytes());
        put(SITE, &[0xb8, 0x27, 0, 0, 0, 0x0f, 0x05, 0xf4]);
        put(
            TF_POPF,
            &[0x9c, 0x48, 0x81, 0x0c, 0x24, 0x00, 0x01, 0x00, 0x00, 0x9d],
        );
        put(TF_SITE - 1, &[0x9d, 0xb8, 0x27, 0, 0, 0, 0x0f, 0x05, 0xf4]);
        put(
            HANDLER,
            &[
                0x66, 0x48, 0x0f, 0x7e, 0xc3, 0xb8, 0x0f, 0, 0, 0, 0x0f, 0x05, 0xf4,
            ],
        );
        put(
            WRGS,
            &[
                0xf3, 0x48, 0x0f, 0xae, 0xdf, 0xb8, 0x27, 0, 0, 0, 0x0f, 0x05, 0xeb, 0xf2,
            ],
        );
        put(SPIN, &[0xb8, 0x27, 0, 0, 0, 0x0f, 0x05, 0xeb, 0xfe]);
        c
    }

    pub struct Env {
        pub host: LinuxHost,
        pub plat: Arc<SeccompTrapPlatform>,
        pub space: SpaceId,
        pub code: HostRegion,
        pub data: HostRegion,
    }

    impl Env {
        pub fn new() -> Self {
            Self::with_config(SeccompTrapConfig::default().with_patch_threshold(THRESHOLD))
        }

        pub fn with_config(config: SeccompTrapConfig) -> Self {
            let registry = Arc::new(BackingRegistry::new());
            let host = LinuxHost::with_registry(Arc::clone(&registry));
            let plat = Arc::new(
                SeccompTrapPlatform::with_registry_and_config(registry, config).expect("platform"),
            );
            let space = plat.new_address_space().expect("space");
            let code = host.alloc_backing(PAGE_SIZE as usize).expect("code");
            write_region_bytes(code.base, 0, &code_page());
            let data = host.alloc_backing(2 * PAGE_SIZE as usize).expect("data");
            let env = Self {
                host,
                plat,
                space,
                code,
                data,
            };
            env.map_code(env.code.id, Prot::READ.union(Prot::EXEC));
            map_backing(
                env.plat.as_ref(),
                space,
                STACK_VA,
                env.data.id,
                0,
                PAGE_SIZE,
                Prot::READ.union(Prot::WRITE),
            )
            .expect("map stack");
            map_backing(
                env.plat.as_ref(),
                space,
                DATA_VA,
                env.data.id,
                PAGE_SIZE,
                PAGE_SIZE,
                Prot::READ.union(Prot::WRITE),
            )
            .expect("map data");
            env
        }

        pub fn map_code(&self, region: RegionId, prot: Prot) {
            map_backing(
                self.plat.as_ref(),
                self.space,
                CODE_VA,
                region,
                0,
                PAGE_SIZE,
                prot,
            )
            .expect("map code");
        }

        pub fn vcpu(&self) -> VcpuId {
            self.plat.new_vcpu(&VcpuConfig::default()).expect("vcpu")
        }

        pub fn regs(&self, off: u64) -> rvisor_kernel_arch::Regs {
            X86_64::init_user_regs(CODE_VA + off, STACK_VA + PAGE_SIZE - 128)
        }

        pub fn stats(&self) -> rvisor_kernel_platform::systrap::x86_64::UsertrapStats {
            self.plat
                .debug_usertrap_stats(self.space)
                .expect("usertrap stats")
        }

        /// Run `vcpu` from `off` until it has trapped there `n` times (each run starts at `off`).
        pub fn hammer(&self, vcpu: VcpuId, off: u64, n: u32, nr: u64) {
            for _ in 0..n {
                let mut r = self.regs(off);
                assert_eq!(self.plat.run(vcpu, self.space, &mut r), Ok(Exit::Syscall));
                assert_eq!(r.orig_rax, nr);
            }
        }

        pub fn code_mapping(&self) -> String {
            let pid = self.plat.stub_pid(self.space).expect("pid");
            let maps = fs::read_to_string(format!("/proc/{pid}/maps")).expect("maps");
            let want = format!("{CODE_VA:08x}-");
            maps.lines()
                .find(|l| l.starts_with(&want))
                .unwrap_or_default()
                .to_owned()
        }
    }

    impl Drop for Env {
        fn drop(&mut self) {
            let _ = self.plat.destroy_address_space(self.space);
            let _ = self.host.release_region(self.code.id);
            let _ = self.host.release_region(self.data.id);
        }
    }

    pub fn has_fsgsbase() -> bool {
        let env = Env::new();
        env.plat
            .debug_stub_layout(env.space)
            .is_some_and(|l| l.has_fsgsbase)
    }
}

/// A site that traps `THRESHOLD` times is patched; afterwards it never raises `SIGSYS`,
/// the stub runs it from a private copy of the page, and the backing bytes stay untouched.
#[test]
fn systrap_x86_64_ut_hot_site_is_patched_and_stops_trapping() {
    if !ut::has_fsgsbase() {
        eprintln!("skipping: no FSGSBASE, patching is off");
        return;
    }
    let env = ut::Env::new();
    let vcpu = env.vcpu();
    let original = ut::code_page();
    assert!(!env.code_mapping().contains("rvisor-usertrap"));

    let mut r = env.regs(ut::LOOP);
    for i in 0..(ut::THRESHOLD as u64 + 1000) {
        assert_eq!(env.plat.run(vcpu, env.space, &mut r), Ok(Exit::Syscall));
        assert_eq!(r.orig_rax, syscall::SYS_GETPID);
        assert_eq!(r.rip, ut::CODE_VA + 7);
        r.rax = i;
    }
    let st = env.stats();
    assert_eq!(st.patched_sites, 1);
    assert_eq!(
        st.sigsys_exits,
        ut::THRESHOLD as u64,
        "zero SIGSYS once patched"
    );
    assert_eq!(st.patched_exits, 1000);
    assert!(
        env.code_mapping().contains("rvisor-usertrap"),
        "patched text must be a stub-private copy: {}",
        env.code_mapping()
    );
    let mut now = vec![0u8; PAGE_SIZE as usize];
    // SAFETY: `code` is a live host backing of one page.
    unsafe {
        core::ptr::copy_nonoverlapping(env.code.base as *const u8, now.as_mut_ptr(), now.len());
    }
    assert!(now == original, "backing memfd bytes must stay unpatched");
}

/// A guest jump to `site + 5` (the old `syscall`) hits `0x06` (`#UD`) and still runs the
/// syscall in `rax`, with the registers a trapped syscall at `site + 5` would have.
#[test]
fn systrap_x86_64_ut_jump_into_patched_site_runs_the_syscall() {
    if !ut::has_fsgsbase() {
        return;
    }
    let env = ut::Env::new();
    let vcpu = env.vcpu();
    env.hammer(vcpu, ut::LOOP, ut::THRESHOLD + 2, syscall::SYS_GETPID);
    assert_eq!(env.stats().patched_sites, 1);
    for _ in 0..3 {
        let mut r = env.regs(ut::JUMP5);
        r.eflags |= eflags::CF | eflags::ZF;
        r.rbx = 0x1234;
        assert_eq!(env.plat.run(vcpu, env.space, &mut r), Ok(Exit::Syscall));
        assert_eq!(r.orig_rax, syscall::SYS_GETUID);
        assert_eq!(r.rax, syscall::SYS_GETUID);
        assert_eq!(r.rip, ut::CODE_VA + 7);
        assert_eq!(r.rcx, ut::CODE_VA + 7);
        assert_eq!(r.r11, r.eflags);
        assert_eq!(
            r.eflags & (eflags::CF | eflags::ZF),
            eflags::CF | eflags::ZF
        );
        assert_eq!(r.rbx, 0x1234);
    }
    assert_eq!(env.stats().ud_exits, 3);
}

/// Every register a `Platform` caller sees after a patched syscall equals what the
/// trapped syscall reported for the same entry state, FP state included.
#[test]
fn systrap_x86_64_ut_patched_registers_equal_trapped_registers() {
    if !ut::has_fsgsbase() {
        return;
    }
    let env = ut::Env::new();
    let vcpu = env.vcpu();
    let mut fp = FpState::default_user();
    for (i, x) in fp.xmm_space.iter_mut().enumerate() {
        *x = [0x0101_0101_0101_0101 * (i as u64 + 1), !(i as u64)];
    }
    fp.mxcsr = 0x1f80 | 0x6000;
    let mut start = env.regs(ut::SITE);
    for (i, reg) in [
        &mut start.rbx,
        &mut start.rcx,
        &mut start.rdx,
        &mut start.rsi,
        &mut start.rdi,
        &mut start.rbp,
        &mut start.r8,
        &mut start.r9,
        &mut start.r10,
        &mut start.r11,
        &mut start.r12,
        &mut start.r13,
        &mut start.r14,
        &mut start.r15,
    ]
    .into_iter()
    .enumerate()
    {
        *reg = 0x1111_0000_0000_0000 * (i as u64 + 1) + 0x77;
    }
    start.rax = 0xdead_beef;
    start.fs_base = ut::DATA_VA + 0x100;
    start.eflags |= eflags::CF
        | eflags::PF
        | eflags::AF
        | eflags::ZF
        | eflags::SF
        | eflags::DF
        | eflags::OF
        | eflags::AC;

    let mut exits = Vec::new();
    let mut fps = Vec::new();
    for _ in 0..(ut::THRESHOLD + 3) {
        env.plat
            .set_fp_state(vcpu, &fx_image(&*env.plat, &fp))
            .expect("set_fp_state");
        let mut r = start;
        assert_eq!(env.plat.run(vcpu, env.space, &mut r), Ok(Exit::Syscall));
        let mut out = vec![0u8; FP_BUF];
        env.plat.get_fp_state(vcpu, &mut out).expect("get_fp_state");
        exits.push(r);
        fps.push(out);
    }
    let st = env.stats();
    assert_eq!(st.sigsys_exits, ut::THRESHOLD as u64);
    assert_eq!(st.patched_exits, 3);
    let trapped = exits[0];
    assert_eq!(trapped.rcx, ut::CODE_VA + ut::SITE + 7);
    assert_eq!(trapped.r11, trapped.eflags);
    for (patched, pfp) in exits[ut::THRESHOLD as usize..]
        .iter()
        .zip(&fps[ut::THRESHOLD as usize..])
    {
        assert_eq!(*patched, trapped, "patched exit registers");
        assert!(*pfp == fps[0], "patched exit FP state");
    }
    assert_eq!(
        FpState::from_le_bytes(fps[0][..FpState::FXSAVE_SIZE].try_into().unwrap()).xmm_space,
        fp.xmm_space
    );
}

/// The patched path's `CMD_SET_FP` clamps MXCSR in the stub with the hardware mask from the
/// read-only page, as the frame path does with the frame's mask: FP bytes in shared memory
/// are not trusted to be loadable.
#[test]
fn systrap_x86_64_ut_patched_set_fp_clamps_mxcsr_in_the_stub() {
    if !ut::has_fsgsbase() {
        return;
    }
    let env = ut::Env::new();
    let vcpu = env.vcpu();
    let mut fp = FpState::default_user();
    fp.mxcsr = 0x1f80 | 0x6000;
    let mxcsr_after_call = || {
        env.plat
            .set_fp_state(vcpu, &fx_image(&*env.plat, &fp))
            .expect("set_fp_state");
        let mut r = env.regs(ut::SITE);
        assert_eq!(env.plat.run(vcpu, env.space, &mut r), Ok(Exit::Syscall));
        let mut out = vec![0u8; FP_BUF];
        env.plat.get_fp_state(vcpu, &mut out).expect("get_fp_state");
        FpState::from_le_bytes(out[..FpState::FXSAVE_SIZE].try_into().unwrap()).mxcsr
    };
    // The first patched exit still loaded its FP state through a signal frame; the one
    // after it loads from the thread parked on the patched path.
    for _ in 0..(ut::THRESHOLD + 2) {
        assert_eq!(mxcsr_after_call(), 0x7f80);
    }
    env.plat.debug_set_stub_mxcsr_mask(env.space, 0x1f80);
    assert_eq!(mxcsr_after_call(), 0x1f80, "stub-side clamp");
    let st = env.stats();
    assert_eq!(st.sigsys_exits, ut::THRESHOLD as u64);
    assert_eq!(st.patched_exits, 3);
}

/// Two vCPUs hammer one site concurrently, across the moment it is patched.
#[test]
fn systrap_x86_64_ut_two_vcpus_hammer_one_site_while_it_is_patched() {
    if !ut::has_fsgsbase() {
        return;
    }
    let env = Arc::new(ut::Env::new());
    let bar = Arc::new(Barrier::new(2));
    let workers: Vec<_> = (0..2u64)
        .map(|w| {
            let env = Arc::clone(&env);
            let bar = Arc::clone(&bar);
            std::thread::spawn(move || {
                let vcpu = env.vcpu();
                let mut r = env.regs(ut::LOOP);
                r.r12 = 0xabc0 + w;
                bar.wait();
                for i in 0..5_000u64 {
                    assert_eq!(env.plat.run(vcpu, env.space, &mut r), Ok(Exit::Syscall));
                    assert_eq!(r.orig_rax, syscall::SYS_GETPID);
                    assert_eq!(r.rip, ut::CODE_VA + 7);
                    assert_eq!(r.r12, 0xabc0 + w);
                    r.rax = i;
                }
                env.plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
            })
        })
        .collect();
    for w in workers {
        w.join().expect("worker");
    }
    let st = env.stats();
    assert_eq!(st.patched_sites, 1);
    assert_eq!(st.sigsys_exits + st.patched_exits + st.ud_exits, 10_000);
    assert!(st.patched_exits > 9_000, "{st:?}");
}

/// `protect` (writable or not), `unmap` and `map` over a patched page drop its patches:
/// the guest then sees its backing again, including bytes written to the backing later.
#[test]
fn systrap_x86_64_ut_protect_unmap_and_remap_drop_patches() {
    if !ut::has_fsgsbase() {
        return;
    }
    let env = ut::Env::new();
    let vcpu = env.vcpu();
    let code_range = GuestRange::new(ut::CODE_VA, PAGE_SIZE);
    let rx = Prot::READ.union(Prot::EXEC);
    let patch = |nr: u64| {
        env.hammer(vcpu, ut::LOOP, ut::THRESHOLD + 2, nr);
        assert_eq!(env.stats().patched_sites, 1);
        assert!(env.code_mapping().contains("rvisor-usertrap"));
    };

    // Writable: the page goes back to its backing and later backing writes are seen.
    patch(syscall::SYS_GETPID);
    env.plat
        .protect(env.space, code_range, rx.union(Prot::WRITE))
        .expect("protect rwx");
    assert_eq!(env.stats().patched_sites, 0);
    assert!(!env.code_mapping().contains("rvisor-usertrap"));
    env.hammer(vcpu, ut::LOOP, ut::THRESHOLD * 2, syscall::SYS_GETPID);
    assert_eq!(
        env.stats().patched_sites,
        0,
        "a writable page is never patched"
    );
    write_region_bytes(env.code.base, 1, &[0x66]); // mov eax, 102
    env.plat
        .protect(env.space, code_range, rx)
        .expect("protect rx");
    env.hammer(vcpu, ut::LOOP, 1, syscall::SYS_GETUID);
    patch(syscall::SYS_GETUID);

    // Read-only and back: patches dropped, the site patches again once hot.
    env.plat
        .protect(env.space, code_range, Prot::READ)
        .expect("protect r");
    assert_eq!(env.stats().patched_sites, 0);
    let mut r = env.regs(ut::LOOP);
    assert_eq!(
        env.plat.run(vcpu, env.space, &mut r),
        Ok(Exit::Fault {
            addr: ut::CODE_VA,
            access: Access::EXEC
        })
    );
    env.plat
        .protect(env.space, code_range, rx)
        .expect("protect rx");
    patch(syscall::SYS_GETUID);

    // Unmap: the guest faults, nothing stays patched.
    env.plat.unmap(env.space, code_range).expect("unmap");
    assert_eq!(env.stats().patched_sites, 0);
    let mut r = env.regs(ut::LOOP);
    assert!(matches!(
        env.plat.run(vcpu, env.space, &mut r),
        Ok(Exit::Fault { addr, .. }) if addr == ut::CODE_VA
    ));

    // Remap another backing, patch it, then map the first one over it.
    let other = env.host.alloc_backing(PAGE_SIZE as usize).expect("other");
    let mut page = ut::code_page();
    page[1] = 110; // getppid
    write_region_bytes(other.base, 0, &page);
    env.map_code(other.id, rx);
    patch(110);
    env.map_code(env.code.id, rx);
    assert_eq!(env.stats().patched_sites, 0);
    env.hammer(vcpu, ut::LOOP, 1, syscall::SYS_GETUID);
    let mut now = vec![0u8; PAGE_SIZE as usize];
    // SAFETY: `other` is a live host backing of one page.
    unsafe { core::ptr::copy_nonoverlapping(other.base as *const u8, now.as_mut_ptr(), now.len()) };
    assert!(now == page, "backing bytes stay unpatched");
    env.plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    env.plat
        .unmap(env.space, code_range)
        .expect("unmap before release");
    env.host.release_region(other.id).expect("release other");
}

/// A writable mapping of the same backing page, in this space or another, drops the
/// patched copy, so the executable view stays coherent with writes through the alias.
#[test]
fn systrap_x86_64_ut_writable_alias_drops_patches() {
    if !ut::has_fsgsbase() {
        return;
    }
    let env = ut::Env::new();
    let vcpu = env.vcpu();
    env.hammer(vcpu, ut::LOOP, ut::THRESHOLD + 2, syscall::SYS_GETPID);
    assert_eq!(env.stats().patched_sites, 1);

    let other = env.plat.new_address_space().expect("second space");
    let alias_va = 0x0200_0000u64;
    map_backing(
        env.plat.as_ref(),
        other,
        alias_va,
        env.code.id,
        0,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("writable alias in another space");
    assert_eq!(env.stats().patched_sites, 0);
    assert!(!env.code_mapping().contains("rvisor-usertrap"));
    env.hammer(vcpu, ut::LOOP, ut::THRESHOLD * 2, syscall::SYS_GETPID);
    assert_eq!(
        env.stats().patched_sites,
        0,
        "a page with a writable alias is never patched"
    );
    env.plat
        .destroy_address_space(other)
        .expect("destroy second space");
    env.plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
}

/// A guest whose `%gs` base is its own (set through `run` or with `wrgsbase`) keeps
/// working through the trap path at patched sites, and its `gs_base` is preserved.
#[test]
fn systrap_x86_64_ut_foreign_gs_base_falls_back_to_trapping() {
    if !ut::has_fsgsbase() {
        return;
    }
    let env = ut::Env::new();
    let vcpu = env.vcpu();
    env.hammer(vcpu, ut::LOOP, ut::THRESHOLD + 2, syscall::SYS_GETPID);
    let before = env.stats();

    // gs_base handed to `run` (as arch_prctl(ARCH_SET_GS) would).
    let mut r = env.regs(ut::LOOP);
    r.gs_base = ut::DATA_VA;
    r.eflags |= eflags::OF | eflags::SF;
    for i in 0..50 {
        assert_eq!(env.plat.run(vcpu, env.space, &mut r), Ok(Exit::Syscall));
        assert_eq!(r.orig_rax, syscall::SYS_GETPID);
        assert_eq!(r.rip, ut::CODE_VA + 7);
        assert_eq!(r.rcx, ut::CODE_VA + 7);
        assert_eq!(r.r11, r.eflags);
        assert_eq!(
            r.eflags & (eflags::OF | eflags::SF),
            eflags::OF | eflags::SF
        );
        assert_eq!(r.gs_base, ut::DATA_VA);
        r.rax = i;
    }
    let st = env.stats();
    assert_eq!(st.ud_exits - before.ud_exits, 50);
    assert_eq!(st.patched_exits, before.patched_exits);

    // gs_base set behind the warden's back with `wrgsbase`.
    let mut r = env.regs(ut::WRGS);
    r.rdi = ut::DATA_VA + 0x800;
    for _ in 0..(ut::THRESHOLD + 50) {
        assert_eq!(env.plat.run(vcpu, env.space, &mut r), Ok(Exit::Syscall));
        assert_eq!(r.orig_rax, syscall::SYS_GETPID);
        assert_eq!(r.gs_base, ut::DATA_VA + 0x800);
    }
    assert_eq!(env.stats().patched_sites, 2);

    // Back to gs_base 0: the fast path again.
    let before = env.stats();
    let mut r = env.regs(ut::LOOP);
    for _ in 0..20 {
        assert_eq!(env.plat.run(vcpu, env.space, &mut r), Ok(Exit::Syscall));
        assert_eq!(r.gs_base, 0);
    }
    assert_eq!(env.stats().patched_exits - before.patched_exits, 20);
}

/// The warden delivers signals at patched syscalls (new rip/rsp, FP state swapped) and the
/// handler returns with a patched `rt_sigreturn`; every register and FP value survives.
#[test]
fn systrap_x86_64_ut_signals_and_rt_sigreturn_during_patched_calls() {
    if !ut::has_fsgsbase() {
        return;
    }
    let env = ut::Env::new();
    let vcpu = env.vcpu();
    let mut base_fp = FpState::default_user();
    base_fp.xmm_space[0][0] = 0x0bad_cafe;
    env.plat
        .set_fp_state(vcpu, &fx_image(&*env.plat, &base_fp))
        .expect("set_fp_state");
    let mut r = env.regs(ut::LOOP);
    r.r13 = 0x1313;
    for i in 0..600u64 {
        assert_eq!(env.plat.run(vcpu, env.space, &mut r), Ok(Exit::Syscall));
        assert_eq!(r.orig_rax, syscall::SYS_GETPID);
        assert_eq!(r.r13, 0x1313);
        r.rax = i;
        if i % 3 != 0 {
            continue;
        }
        // Deliver a signal: save context, enter the handler with marker FP state.
        let saved = r;
        let mut saved_fp = vec![0u8; FP_BUF];
        env.plat
            .get_fp_state(vcpu, &mut saved_fp)
            .expect("get_fp_state");
        assert_eq!(
            FpState::from_le_bytes(saved_fp[..FpState::FXSAVE_SIZE].try_into().unwrap()).xmm_space
                [0],
            base_fp.xmm_space[0]
        );
        let mut fp = base_fp;
        fp.xmm_space[0][0] = 0x5100 + i;
        env.plat
            .set_fp_state(vcpu, &fx_image(&*env.plat, &fp))
            .expect("set handler fp");
        r.rip = ut::CODE_VA + ut::HANDLER;
        r.rsp -= 512;
        r.rdi = 10;
        assert_eq!(env.plat.run(vcpu, env.space, &mut r), Ok(Exit::Syscall));
        assert_eq!(r.orig_rax, syscall::SYS_RT_SIGRETURN);
        assert_eq!(r.rbx, 0x5100 + i, "handler saw the signal FP state");
        // rt_sigreturn: restore the interrupted context.
        r = saved;
        env.plat.set_fp_state(vcpu, &saved_fp).expect("restore fp");
    }
    assert_eq!(
        env.stats().patched_sites,
        2,
        "both the loop and rt_sigreturn sites"
    );
    let mut out = vec![0u8; FP_BUF];
    env.plat.get_fp_state(vcpu, &mut out).expect("get_fp_state");
    assert_eq!(
        FpState::from_le_bytes(out[..FpState::FXSAVE_SIZE].try_into().unwrap()).xmm_space[0],
        base_fp.xmm_space[0]
    );
}

/// Single-stepping reaches a patched site: `TF` from `popf` reports `SIGTRAP` at the site
/// (never inside the stub), and stepping on runs the syscall.
#[test]
fn systrap_x86_64_ut_single_step_onto_patched_site() {
    if !ut::has_fsgsbase() {
        return;
    }
    let env = ut::Env::new();
    let vcpu = env.vcpu();
    env.hammer(vcpu, ut::TF_SITE, ut::THRESHOLD + 2, syscall::SYS_GETPID);
    assert_eq!(env.stats().patched_sites, 1);
    let mut r = env.regs(ut::TF_POPF);
    match env.plat.run(vcpu, env.space, &mut r) {
        Ok(Exit::Signal(info)) => assert_eq!(info.signo, SIGTRAP),
        other => panic!("expected SIGTRAP, got {other:?}"),
    }
    assert_eq!(r.rip, ut::CODE_VA + ut::TF_SITE);
    r.eflags |= eflags::TF; // still stepping, as a tracer would resume it
    assert_eq!(env.plat.run(vcpu, env.space, &mut r), Ok(Exit::Syscall));
    assert_eq!(r.orig_rax, syscall::SYS_GETPID);
    assert_eq!(r.rip, ut::CODE_VA + ut::TF_SITE + 7);
}

/// Kicks at random moments around patched syscalls (before `run`, during the patched
/// handshake, while the guest spins after it) always end the run with `Exit::Kicked`.
#[test]
fn systrap_x86_64_ut_kick_during_patched_calls_is_never_lost() {
    if !ut::has_fsgsbase() {
        return;
    }
    let env = Arc::new(ut::Env::new());
    let vcpu = env.vcpu();
    env.hammer(vcpu, ut::SPIN, ut::THRESHOLD + 2, syscall::SYS_GETPID);
    let (go_tx, go_rx) = std::sync::mpsc::channel::<u64>();
    let kicker = {
        let env = Arc::clone(&env);
        std::thread::spawn(move || {
            while let Ok(delay_ns) = go_rx.recv() {
                let t = Instant::now();
                while t.elapsed() < Duration::from_nanos(delay_ns) {
                    core::hint::spin_loop();
                }
                env.plat.kick(vcpu).expect("kick");
            }
        })
    };
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let driver = {
        let env = Arc::clone(&env);
        std::thread::spawn(move || {
            let mut seed = 0x9e37_79b9_7f4a_7c15u64;
            let mut kicked = 0;
            for _ in 0..1_500 {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                let mut r = env.regs(ut::SPIN);
                go_tx.send(seed % 40_000).expect("go");
                // The kick lands before, during or after the patched syscall; either way
                // the run that spins afterwards must end.
                loop {
                    match env.plat.run(vcpu, env.space, &mut r) {
                        Ok(Exit::Syscall) => assert_eq!(r.orig_rax, syscall::SYS_GETPID),
                        Ok(Exit::Kicked) => break,
                        other => panic!("unexpected exit {other:?}"),
                    }
                }
                kicked += 1;
            }
            done_tx.send(kicked).expect("done");
        })
    };
    let kicked = done_rx
        .recv_timeout(Duration::from_secs(120))
        .expect("a kick was lost: run never returned");
    assert_eq!(kicked, 1_500);
    driver.join().expect("driver");
    kicker.join().expect("kicker");
    assert_eq!(env.stats().patched_sites, 1);
    assert!(env.stats().patched_exits > 0);
}

/// With patching off (or `RVISOR_SYSTRAP_PATCH=0` in the default config) nothing is patched.
#[test]
fn systrap_x86_64_ut_patching_off_never_patches() {
    let env = ut::Env::with_config(SeccompTrapConfig::default().with_patch_threshold(0));
    let vcpu = env.vcpu();
    env.hammer(vcpu, ut::LOOP, 200, syscall::SYS_GETPID);
    let st = env.stats();
    assert_eq!(st.patched_sites, 0);
    assert_eq!(st.sigsys_exits, 200);
    assert!(!env.code_mapping().contains("rvisor-usertrap"));
}

/// Regression for forged MM completions: while another vCPU of the space keeps copying
/// `mm_seq` into the RW ack hint and `mm_arg0` into the RW result, `protect` must still
/// revoke access before returning, and back-to-back maps must never skip or mix requests.
#[test]
fn systrap_x86_64_mt_forged_mm_completions_do_not_skip_or_mix_requests() {
    let plat = systrap_mt();
    let env = mt::Env::new(Arc::clone(&plat));
    let layout = plat.debug_stub_layout(env.space).expect("layout");
    let mut r = env.regs(mt::FORGER);
    r.rdi = layout.mm_req_addr;
    r.rsi = layout.proc_shm_addr;
    let forger = env.start(r);
    std::thread::sleep(Duration::from_millis(5));
    assert!(forger.still_running());

    let probe = GuestRange::new(mt::PROBE_VA, PAGE_SIZE);
    let rw = Prot::READ.union(Prot::WRITE);
    for round in 0..3u64 {
        mt::revoke_running(
            &env,
            mt::READ_PROBE,
            0x240 + 8 * round,
            Access::READ,
            || {
                plat.protect(env.space, probe, Prot::NONE)
                    .expect("protect NONE")
            },
        );
        plat.protect(env.space, probe, rw).expect("restore probe");
    }

    let (x, y) = (0x00d5_0000u64, 0x00d6_0000u64);
    for round in 0..20u64 {
        let a = env
            .host
            .alloc_backing(PAGE_SIZE as usize)
            .expect("backing A");
        let b = env
            .host
            .alloc_backing(PAGE_SIZE as usize)
            .expect("backing B");
        write_region_u64(a.base, 0, 0xaaaa_0000 + round);
        write_region_u64(b.base, 0, 0xbbbb_0000 + round);
        map_backing(plat.as_ref(), env.space, x, a.id, 0, PAGE_SIZE, Prot::READ).expect("map A");
        map_backing(plat.as_ref(), env.space, y, b.id, 0, PAGE_SIZE, Prot::READ).expect("map B");
        for (va, want) in [(x, 0xaaaa_0000 + round), (y, 0xbbbb_0000 + round)] {
            let mut r = env.regs(mt::READ_ONE);
            r.rdi = va;
            let (exit, out) = env.start(r).wait();
            assert_eq!(exit, Ok(Exit::Syscall));
            assert_eq!(out.rbx, want, "round {round}: wrong backing at {va:#x}");
        }
        plat.unmap(env.space, GuestRange::new(x, PAGE_SIZE))
            .expect("unmap X");
        plat.unmap(env.space, GuestRange::new(y, PAGE_SIZE))
            .expect("unmap Y");
        env.host.release_region(a.id).expect("release A");
        env.host.release_region(b.id).expect("release B");
    }
    assert!(forger.still_running());
    assert_eq!(forger.kick_and_wait(plat.as_ref()), Ok(Exit::Kicked));
}

/// A private-file page can hold the guest's CoW writes, which a copy made from the file
/// would undo: such pages are never patched, and the guest keeps seeing its own bytes.
#[test]
fn systrap_x86_64_ut_private_file_pages_are_never_patched() {
    if !ut::has_fsgsbase() {
        return;
    }
    let env = ut::Env::new();
    let vcpu = env.vcpu();
    let tmp = TempDir::new("ut-private");
    let path = tmp.0.join("text.bin");
    fs::write(&path, ut::code_page()).expect("write text.bin");
    let src = env
        .host
        .register_readonly_file(File::open(&path).expect("open text.bin"))
        .expect("register text.bin");
    let file = env
        .host
        .map_readonly_private(src, 0, PAGE_SIZE as usize)
        .expect("map text.bin");
    env.map_code(file.id, Prot::READ.union(Prot::EXEC));
    env.hammer(vcpu, ut::LOOP, ut::THRESHOLD * 4, syscall::SYS_GETPID);
    assert_eq!(env.stats().patched_sites, 0);
    assert!(!env.code_mapping().contains("rvisor-usertrap"));
    env.plat
        .unmap(env.space, GuestRange::new(ut::CODE_VA, PAGE_SIZE))
        .expect("unmap");
    env.plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    env.host.release_region(file.id).expect("release file");
    env.host.unregister_source(src).expect("unregister");
}

/// Destroying or dropping never-run address spaces whose pipelined slot-0 vCPU thread may
/// still be booting (or already parked at `STATE_STUB_READY`) leaves zero unreaped
/// children/zombies and zero leaked file descriptors.
#[test]
fn systrap_x86_64_pipelined_slot0_destroy_before_run_leaves_zero_leaks() {
    const HELPER_ENV: &str = "RVISOR_SYSTRAP_SLOT0_LEAK_HELPER";
    const PR_SET_CHILD_SUBREAPER: core::ffi::c_int = 36;

    if std::env::var_os(HELPER_ENV).is_none() {
        struct ChildGuard(Option<std::process::Child>);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                if let Some(mut child) = self.0.take() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }
        let exe = std::env::current_exe().expect("current_exe");
        let child = std::process::Command::new(exe)
            .env(HELPER_ENV, "1")
            .args([
                "--exact",
                "systrap_x86_64_pipelined_slot0_destroy_before_run_leaves_zero_leaks",
                "--nocapture",
            ])
            .spawn()
            .expect("spawn isolated subreaper helper");
        let mut guard = ChildGuard(Some(child));
        let status = guard
            .0
            .as_mut()
            .expect("child")
            .wait()
            .expect("wait helper");
        guard.0 = None;
        assert!(
            status.success(),
            "subreaper leak-check helper failed: {status}"
        );
        return;
    }

    fn count_self_fds() -> usize {
        fs::read_dir("/proc/self/fd")
            .expect("read /proc/self/fd")
            .filter_map(Result::ok)
            .count()
    }

    // Become a subreaper so any leaked or reparented descendant is caught by waitpid(-1).
    // SAFETY: `prctl(PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0)` takes integer arguments.
    let rc = unsafe { prctl(PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) };
    assert_eq!(rc, 0, "PR_SET_CHILD_SUBREAPER failed");

    // Warm up process-global singletons (sealed code memfd, raw-cloned spawner) once
    // before recording the baseline fd count.
    drop(SeccompTrapPlatform::new().expect("warmup platform"));
    let fds_before = count_self_fds();

    {
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let plat = SeccompTrapPlatform::with_registry(Arc::clone(&registry)).expect("platform");
        let mem = host
            .alloc_backing(PAGE_SIZE as usize)
            .expect("alloc_backing");

        // 32 never-run spaces mixing immediate destroy, destroy after map, and brief-delay
        // destroy so slot 0 is hit both in-flight and parked at STATE_STUB_READY.
        for i in 0..32usize {
            let space = plat.new_address_space().expect("new_address_space");
            match i % 3 {
                0 => {}
                1 => {
                    map_backing(
                        &plat,
                        space,
                        0x0040_0000,
                        mem.id,
                        0,
                        PAGE_SIZE,
                        Prot::READ.union(Prot::EXEC),
                    )
                    .expect("map");
                }
                _ => {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            plat.destroy_address_space(space)
                .expect("destroy_address_space");
        }

        // 4 more never-run spaces cleaned up via `drop(plat)`.
        for _ in 0..4 {
            let _space = plat.new_address_space().expect("held space");
        }

        drop(plat);
        host.release_region(mem.id).expect("release_region");
    }

    // Zero remaining children or zombies under this subreaper.
    let mut status: core::ffi::c_int = 0;
    // SAFETY: `waitpid(-1, &mut status, WNOHANG)` checks for any remaining child process.
    let wrc = unsafe {
        waitpid(-1, &raw mut status, 1 /* WNOHANG */)
    };
    let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
    assert!(
        wrc == -1 && err == Errno::ECHILD.raw(),
        "leaked child/zombie remained after destroy/drop: waitpid(-1)={wrc}, errno={err}"
    );

    let fds_after = count_self_fds();
    assert_eq!(
        fds_after, fds_before,
        "file descriptor leak: before={fds_before}, after={fds_after}"
    );
}

/// Racing slot-0 first-run adoption against concurrent slot-1 creation and `BOOT_SIG`
/// delivery across 16 fresh address spaces must never lose `BOOT_SIG` or hang.
#[test]
fn systrap_x86_64_pipelined_slot0_concurrent_first_run_and_slot1_creation() {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat = Arc::new(SeccompTrapPlatform::with_registry(Arc::clone(&registry)).expect("plat"));
    let mem = host
        .alloc_backing(PAGE_SIZE as usize)
        .expect("alloc_backing");
    // `mov eax, 39 (SYS_GETPID); syscall`
    let code: [u8; 7] = [0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05];
    write_region_bytes(mem.base, 0, &code);

    const CODE_VA: u64 = 0x0040_0000;
    const STACK_TOP: u64 = 0x7eff_ff00_0000;

    for round in 0..16usize {
        let space = plat.new_address_space().expect("new_address_space");
        map_backing(
            plat.as_ref(),
            space,
            CODE_VA,
            mem.id,
            0,
            PAGE_SIZE,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");

        let vcpu_a = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu_a");
        let vcpu_b = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu_b");
        let barrier = Arc::new(Barrier::new(2));

        let spawn_runner = |vcpu: VcpuId| {
            let plat = Arc::clone(&plat);
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                let mut regs = X86_64::init_user_regs(CODE_VA, STACK_TOP);
                barrier.wait();
                let exit = plat.run(vcpu, space, &mut regs);
                (exit, regs.orig_rax)
            })
        };

        let ha = spawn_runner(vcpu_a);
        let hb = spawn_runner(vcpu_b);
        let (exit_a, nr_a) = ha.join().expect("thread A panicked");
        let (exit_b, nr_b) = hb.join().expect("thread B panicked");

        assert_eq!(exit_a, Ok(Exit::Syscall), "round {round}: vcpu_a exit");
        assert_eq!(nr_a, syscall::SYS_GETPID, "round {round}: vcpu_a orig_rax");
        assert_eq!(exit_b, Ok(Exit::Syscall), "round {round}: vcpu_b exit");
        assert_eq!(nr_b, syscall::SYS_GETPID, "round {round}: vcpu_b orig_rax");

        plat.destroy_vcpu(vcpu_a).expect("destroy vcpu_a");
        plat.destroy_vcpu(vcpu_b).expect("destroy vcpu_b");
        plat.destroy_address_space(space)
            .expect("destroy_address_space");
    }

    drop(plat);
    host.release_region(mem.id).expect("release_region");
}

// ---------------------------------------------------------------------------
// Platform::reset_vcpu acceptance tests (x86-64 SeccompTrapPlatform)
// ---------------------------------------------------------------------------

mod systrap_reset_helpers {
    use super::*;

    pub const CODE_VA: u64 = 0x0000_0000_0040_0000;
    pub const STACK_VA: u64 = 0x0000_0000_0050_0000;
    pub const STACK_TOP: u64 = STACK_VA + PAGE_SIZE - 8;
    pub const OUT_VA: u64 = 0x0000_0000_0060_0000;
    pub const TLS_FS_VA: u64 = 0x0000_0000_0070_0000;
    pub const TLS_GS_VA: u64 = 0x0000_0000_0071_0000;

    /// `mov eax, 39 (SYS_getpid); syscall`
    pub const CODE_GETPID: [u8; 7] = [0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05];

    /// Task A: load `ds`/`es = 0x2b (USER_DS)`, zero `fs`/`gs` (clearing hardware bases),
    /// set `DF=1` and `AC=1`, then `syscall`.
    #[rustfmt::skip]
    pub const CODE_TASK_A: [u8; 32] = [
        0x66, 0xb8, 0x2b, 0x00,             // mov ax, 0x2b (USER_DS)
        0x8e, 0xd8,                         // mov ds, ax
        0x8e, 0xc0,                         // mov es, ax
        0x31, 0xc0,                         // xor eax, eax
        0x8e, 0xe0,                         // mov fs, ax (null -> clears FS.base)
        0x8e, 0xe8,                         // mov gs, ax (null -> clears GS.base)
        0xfd,                               // std (DF=1)
        0x9c,                               // pushfq
        0x48, 0x81, 0x0c, 0x24, 0x00, 0x00, 0x04, 0x00, // or qword ptr [rsp], 0x40000 (AC=1)
        0x9d,                               // popfq
        0xb8, 0x27, 0x00, 0x00, 0x00,       // mov eax, 39 (SYS_getpid)
        0x0f, 0x05,                         // syscall
    ];

    /// Task B: store all 16 GPRs, RFLAGS, DS/ES/FS/GS selectors, and `fs:[0]`/`gs:[0]`
    /// into `[rdi + 0x00 .. 0xb8)` before modifying any register, then `syscall`.
    #[rustfmt::skip]
    pub const CODE_TASK_B_PROBE: [u8; 159] = [
        0x48, 0x89, 0x07,                   // mov [rdi+0x00], rax
        0x48, 0x89, 0x5f, 0x08,             // mov [rdi+0x08], rbx
        0x48, 0x89, 0x4f, 0x10,             // mov [rdi+0x10], rcx
        0x48, 0x89, 0x57, 0x18,             // mov [rdi+0x18], rdx
        0x48, 0x89, 0x77, 0x20,             // mov [rdi+0x20], rsi
        0x48, 0x89, 0x7f, 0x28,             // mov [rdi+0x28], rdi
        0x48, 0x89, 0x6f, 0x30,             // mov [rdi+0x30], rbp
        0x48, 0x89, 0x67, 0x38,             // mov [rdi+0x38], rsp
        0x4c, 0x89, 0x47, 0x40,             // mov [rdi+0x40], r8
        0x4c, 0x89, 0x4f, 0x48,             // mov [rdi+0x48], r9
        0x4c, 0x89, 0x57, 0x50,             // mov [rdi+0x50], r10
        0x4c, 0x89, 0x5f, 0x58,             // mov [rdi+0x58], r11
        0x4c, 0x89, 0x67, 0x60,             // mov [rdi+0x60], r12
        0x4c, 0x89, 0x6f, 0x68,             // mov [rdi+0x68], r13
        0x4c, 0x89, 0x77, 0x70,             // mov [rdi+0x70], r14
        0x4c, 0x89, 0x7f, 0x78,             // mov [rdi+0x78], r15
        0x9c,                               // pushfq
        0x58,                               // pop rax
        0x48, 0x89, 0x87, 0x80, 0x00, 0x00, 0x00, // mov [rdi+0x80], rax (RFLAGS)
        0x31, 0xc0, 0x66, 0x8c, 0xd8, 0x48, 0x89, 0x87, 0x88, 0x00, 0x00, 0x00, // ds -> +0x88
        0x31, 0xc0, 0x66, 0x8c, 0xc0, 0x48, 0x89, 0x87, 0x90, 0x00, 0x00, 0x00, // es -> +0x90
        0x31, 0xc0, 0x66, 0x8c, 0xe0, 0x48, 0x89, 0x87, 0x98, 0x00, 0x00, 0x00, // fs -> +0x98
        0x31, 0xc0, 0x66, 0x8c, 0xe8, 0x48, 0x89, 0x87, 0xa0, 0x00, 0x00, 0x00, // gs -> +0xa0
        0x64, 0x48, 0x8b, 0x04, 0x25, 0x00, 0x00, 0x00, 0x00, // mov rax, fs:[0]
        0x48, 0x89, 0x87, 0xa8, 0x00, 0x00, 0x00, // fs:[0] -> +0xa8
        0x65, 0x48, 0x8b, 0x04, 0x25, 0x00, 0x00, 0x00, 0x00, // mov rax, gs:[0]
        0x48, 0x89, 0x87, 0xb0, 0x00, 0x00, 0x00, // gs:[0] -> +0xb0
        0xb8, 0x27, 0x00, 0x00, 0x00,       // mov eax, 39 (SYS_getpid)
        0x0f, 0x05,                         // syscall
    ];

    /// `paddq xmm0, xmm1; movdqa xmm2, xmm0; paddq xmm2, xmm1; mov eax, 39; syscall`
    pub const CODE_FP_ADD: [u8; 19] = [
        0x66, 0x0f, 0xd4, 0xc1, // paddq xmm0, xmm1
        0x66, 0x0f, 0x6f, 0xd0, // movdqa xmm2, xmm0
        0x66, 0x0f, 0xd4, 0xd1, // paddq xmm2, xmm1
        0xb8, 0x27, 0x00, 0x00, 0x00, // mov eax, 39
        0x0f, 0x05, // syscall
    ];

    pub fn make_fp(base: u64, xmm0: [u64; 2], xmm1: [u64; 2], mxcsr: u32) -> FpState {
        let mut fp = FpState::default();
        for (i, slot) in fp.xmm_space.iter_mut().enumerate() {
            *slot = [
                base.wrapping_add((i as u64) * 3 + 1),
                base.wrapping_add((i as u64) * 5 + 2),
            ];
        }
        fp.xmm_space[0] = xmm0;
        fp.xmm_space[1] = xmm1;
        fp.mxcsr = mxcsr;
        fp
    }

    pub fn fp_from_image(buf: &[u8]) -> FpState {
        let fixed: &[u8; FpState::FXSAVE_SIZE] = buf[..FpState::FXSAVE_SIZE].try_into().unwrap();
        FpState::from_le_bytes(fixed)
    }

    pub fn join_within<T>(h: std::thread::JoinHandle<T>, secs: u64, label: &str) -> T {
        let deadline = Instant::now() + Duration::from_secs(secs);
        while !h.is_finished() {
            assert!(Instant::now() < deadline, "{label} timed out after {secs}s");
            std::thread::sleep(Duration::from_millis(2));
        }
        h.join().expect("thread panicked")
    }
}

#[test]
fn systrap_x86_64_reset_vcpu_unknown_destroyed_never_ran_and_reuse() {
    use systrap_reset_helpers::{CODE_GETPID, CODE_VA, STACK_TOP};

    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat = SeccompTrapPlatform::with_registry(Arc::clone(&registry)).expect("plat");
    let p: &dyn Platform = &plat;

    assert_eq!(
        p.reset_vcpu(VcpuId(999_999)),
        Err(PlatformError::InvalidArgument)
    );

    let space_a = p.new_address_space().expect("space_a");
    let space_b = p.new_address_space().expect("space_b");
    let mem = host.alloc_backing(PAGE_SIZE as usize).expect("mem");
    write_region_bytes(mem.base, 0, &CODE_GETPID);
    for space in [space_a, space_b] {
        map_backing(
            p,
            space,
            CODE_VA,
            mem.id,
            0,
            PAGE_SIZE,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
    }

    let vcpu = p
        .new_vcpu(&VcpuConfig {
            id: VcpuId(201),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu");
    p.reset_vcpu(vcpu).expect("reset never-ran vcpu");

    for (space, seed) in [(space_a, 1u64), (space_b, 2), (space_a, 3)] {
        let mut regs = X86_64::init_user_regs(CODE_VA, STACK_TOP);
        regs.rbx = 0x1111_0000 | seed;
        regs.r12 = 0x2222_0000 | seed;
        assert_eq!(p.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        assert_eq!(regs.orig_rax, syscall::SYS_GETPID);
        assert_eq!(regs.rip, CODE_VA + CODE_GETPID.len() as u64);
        assert_eq!(regs.rbx, 0x1111_0000 | seed);
        assert_eq!(regs.r12, 0x2222_0000 | seed);
        p.reset_vcpu(vcpu).expect("reset after run");
    }

    p.destroy_vcpu(vcpu).expect("destroy_vcpu");
    assert_eq!(
        p.reset_vcpu(vcpu),
        Err(PlatformError::InvalidArgument),
        "reset_vcpu must refuse destroyed id"
    );

    p.destroy_address_space(space_b).expect("destroy space_b");
    p.destroy_address_space(space_a).expect("destroy space_a");
    drop(plat);
    host.release_region(mem.id).expect("release mem");
}

#[test]
fn systrap_x86_64_reset_vcpu_clears_latched_kick() {
    use systrap_reset_helpers::{CODE_GETPID, CODE_VA, STACK_TOP};

    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat = SeccompTrapPlatform::with_registry(Arc::clone(&registry)).expect("plat");
    let p: &dyn Platform = &plat;

    let space = p.new_address_space().expect("space");
    let mem = host.alloc_backing(PAGE_SIZE as usize).expect("mem");
    write_region_bytes(mem.base, 0, &CODE_GETPID);
    map_backing(
        p,
        space,
        CODE_VA,
        mem.id,
        0,
        PAGE_SIZE,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");

    let vcpu = p.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let mut regs = X86_64::init_user_regs(CODE_VA, STACK_TOP);

    // Control: without reset_vcpu, a latched kick returns Exit::Kicked.
    p.kick(vcpu).expect("control kick");
    assert_eq!(p.run(vcpu, space, &mut regs), Ok(Exit::Kicked));
    assert_eq!(regs.rip, CODE_VA);

    // Pre-run kick cleared by reset_vcpu.
    p.kick(vcpu).expect("pre-kick 1");
    p.reset_vcpu(vcpu).expect("reset clears kick 1");
    assert_eq!(p.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(regs.orig_rax, syscall::SYS_GETPID);

    // Post-run kick cleared by reset_vcpu.
    regs = X86_64::init_user_regs(CODE_VA, STACK_TOP);
    p.kick(vcpu).expect("pre-kick 2");
    p.reset_vcpu(vcpu).expect("reset clears kick 2");
    assert_eq!(p.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(regs.orig_rax, syscall::SYS_GETPID);

    // Kick after reset still works.
    regs = X86_64::init_user_regs(CODE_VA, STACK_TOP);
    p.kick(vcpu).expect("post-reset kick");
    assert_eq!(p.run(vcpu, space, &mut regs), Ok(Exit::Kicked));

    p.destroy_vcpu(vcpu).expect("destroy_vcpu");
    p.destroy_address_space(space).expect("destroy space");
    drop(plat);
    host.release_region(mem.id).expect("release mem");
}

#[test]
fn systrap_x86_64_reset_vcpu_nothing_crosses() {
    use systrap_reset_helpers::{
        CODE_TASK_A, CODE_TASK_B_PROBE, CODE_VA, OUT_VA, STACK_TOP, STACK_VA, TLS_FS_VA, TLS_GS_VA,
    };

    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat = SeccompTrapPlatform::with_registry(Arc::clone(&registry)).expect("plat");
    let p: &dyn Platform = &plat;

    let space_a = p.new_address_space().expect("space_a");
    let space_b = p.new_address_space().expect("space_b");
    let page = PAGE_SIZE as usize;
    let reg_a = host.alloc_backing(5 * page).expect("reg_a");
    let reg_b = host.alloc_backing(5 * page).expect("reg_b");
    write_region_bytes(reg_a.base, 0, &CODE_TASK_A);
    write_region_bytes(reg_b.base, 0, &CODE_TASK_B_PROBE);

    let fs_a = 0xaaaa_1111_2222_3333u64;
    let gs_a = 0xaaaa_4444_5555_6666u64;
    let fs_b = 0xbbbb_7777_8888_9999u64;
    let gs_b = 0xbbbb_cafe_babe_1234u64;
    write_region_u64(reg_a.base, 3 * page, fs_a);
    write_region_u64(reg_a.base, 4 * page, gs_a);
    write_region_u64(reg_b.base, 3 * page, fs_b);
    write_region_u64(reg_b.base, 4 * page, gs_b);

    let rw = Prot::READ.union(Prot::WRITE);
    let rx = Prot::READ.union(Prot::EXEC);
    for (space, reg_id) in [(space_a, reg_a.id), (space_b, reg_b.id)] {
        map_backing(p, space, CODE_VA, reg_id, 0, PAGE_SIZE, rx).expect("map code");
        map_backing(p, space, STACK_VA, reg_id, PAGE_SIZE, PAGE_SIZE, rw).expect("map stack");
        map_backing(p, space, OUT_VA, reg_id, 2 * PAGE_SIZE, PAGE_SIZE, rw).expect("map out");
        map_backing(p, space, TLS_FS_VA, reg_id, 3 * PAGE_SIZE, PAGE_SIZE, rw).expect("map fs");
        map_backing(p, space, TLS_GS_VA, reg_id, 4 * PAGE_SIZE, PAGE_SIZE, rw).expect("map gs");
    }

    let make_b_regs = || {
        let mut r = X86_64::init_user_regs(CODE_VA, STACK_TOP);
        r.rax = 0x0101_0101_0101_0101;
        r.rbx = 0x0202_0202_0202_0202;
        r.rcx = 0x0303_0303_0303_0303;
        r.rdx = 0x0404_0404_0404_0404;
        r.rsi = 0x0505_0505_0505_0505;
        r.rdi = OUT_VA;
        r.rbp = 0x0606_0606_0606_0606;
        r.r8 = 0x0808_0808_0808_0808;
        r.r9 = 0x0909_0909_0909_0909;
        r.r10 = 0x0a0a_0a0a_0a0a_0a0a;
        r.r11 = 0x0b0b_0b0b_0b0b_0b0b;
        r.r12 = 0x0c0c_0c0c_0c0c_0c0c;
        r.r13 = 0x0d0d_0d0d_0d0d_0d0d;
        r.r14 = 0x0e0e_0e0e_0e0e_0e0e;
        r.r15 = 0x0f0f_0f0f_0f0f_0f0f;
        r.fs_base = TLS_FS_VA;
        r.gs_base = TLS_GS_VA;
        r
    };

    // Baseline from a brand-new vCPU running Task B in space_b.
    let fresh = p.new_vcpu(&VcpuConfig::default()).expect("fresh");
    let mut fresh_regs = make_b_regs();
    assert_eq!(p.run(fresh, space_b, &mut fresh_regs), Ok(Exit::Syscall));
    let mut expected_words = [0u64; 23];
    for (i, slot) in expected_words.iter_mut().enumerate() {
        *slot = read_region_u64(reg_b.base, 2 * page + i * 8);
    }
    p.destroy_vcpu(fresh).expect("destroy fresh");

    // Task A runs on `vcpu` in space_a and dirties GPRs, DS/ES, FS/GS, DF, AC.
    let vcpu = p.new_vcpu(&VcpuConfig::default()).expect("vcpu");
    let mut regs_a = X86_64::init_user_regs(CODE_VA, STACK_TOP);
    regs_a.rax = 0xaaaa_0000_0000_0001;
    regs_a.rbx = 0xaaaa_0000_0000_0002;
    regs_a.rcx = 0xaaaa_0000_0000_0003;
    regs_a.rdx = 0xaaaa_0000_0000_0004;
    regs_a.rsi = 0xaaaa_0000_0000_0005;
    regs_a.rdi = 0xaaaa_0000_0000_0006;
    regs_a.rbp = 0xaaaa_0000_0000_0007;
    regs_a.r8 = 0xaaaa_0000_0000_0008;
    regs_a.r9 = 0xaaaa_0000_0000_0009;
    regs_a.r10 = 0xaaaa_0000_0000_000a;
    regs_a.r11 = 0xaaaa_0000_0000_000b;
    regs_a.r12 = 0xaaaa_0000_0000_000c;
    regs_a.r13 = 0xaaaa_0000_0000_000d;
    regs_a.r14 = 0xaaaa_0000_0000_000e;
    regs_a.r15 = 0xaaaa_0000_0000_000f;
    regs_a.fs_base = TLS_FS_VA;
    regs_a.gs_base = TLS_GS_VA;
    regs_a.eflags |= eflags::CF | eflags::ZF | eflags::OF;
    assert_eq!(p.run(vcpu, space_a, &mut regs_a), Ok(Exit::Syscall));
    assert_ne!(regs_a.eflags & eflags::DF, 0, "Task A must have set DF");
    assert_ne!(regs_a.eflags & eflags::AC, 0, "Task A must have set AC");

    // Reset vCPU and run Task B in space_b.
    p.reset_vcpu(vcpu).expect("reset_vcpu");
    write_region_bytes(reg_b.base, 2 * page, &[0u8; 23 * 8]);
    let mut regs_b = make_b_regs();
    assert_eq!(p.run(vcpu, space_b, &mut regs_b), Ok(Exit::Syscall));

    let labels = [
        "rax", "rbx", "rcx", "rdx", "rsi", "rdi", "rbp", "rsp", "r8", "r9", "r10", "r11", "r12",
        "r13", "r14", "r15", "rflags", "ds", "es", "fs", "gs", "fs:[0]", "gs:[0]",
    ];
    for (i, label) in labels.iter().enumerate() {
        let got = read_region_u64(reg_b.base, 2 * page + i * 8);
        assert_eq!(
            got, expected_words[i],
            "Task B observed stale {label}: got={got:#x} expected={:#x}",
            expected_words[i]
        );
    }
    assert_eq!(
        read_region_u64(reg_b.base, 2 * page + 16 * 8) & (eflags::DF | eflags::AC | eflags::TF),
        0
    );
    assert_eq!(read_region_u64(reg_b.base, 2 * page + 21 * 8), fs_b);
    assert_eq!(read_region_u64(reg_b.base, 2 * page + 22 * 8), gs_b);

    // Same-space #1693 stale-base check: Task A clears FS/GS in space_a, reset, Task B reads them.
    write_region_bytes(reg_a.base, 0, &CODE_TASK_A);
    let mut regs_a2 = X86_64::init_user_regs(CODE_VA, STACK_TOP);
    regs_a2.fs_base = TLS_FS_VA;
    regs_a2.gs_base = TLS_GS_VA;
    assert_eq!(p.run(vcpu, space_a, &mut regs_a2), Ok(Exit::Syscall));
    p.reset_vcpu(vcpu).expect("reset_vcpu same-space");

    write_region_bytes(reg_a.base, 0, &CODE_TASK_B_PROBE);
    write_region_bytes(reg_a.base, 2 * page, &[0u8; 23 * 8]);
    let mut regs_b_same = make_b_regs();
    assert_eq!(p.run(vcpu, space_a, &mut regs_b_same), Ok(Exit::Syscall));
    assert_eq!(
        read_region_u64(reg_a.base, 2 * page + 21 * 8),
        fs_a,
        "same-space fs:[0]"
    );
    assert_eq!(
        read_region_u64(reg_a.base, 2 * page + 22 * 8),
        gs_a,
        "same-space gs:[0]"
    );

    p.destroy_vcpu(vcpu).expect("destroy_vcpu");
    p.destroy_address_space(space_b).expect("destroy space_b");
    p.destroy_address_space(space_a).expect("destroy space_a");
    drop(plat);
    host.release_region(reg_b.id).expect("release reg_b");
    host.release_region(reg_a.id).expect("release reg_a");
}

#[test]
fn systrap_x86_64_reset_vcpu_releases_thread_and_destroys_previous_space() {
    use systrap_reset_helpers::{CODE_GETPID, CODE_VA, STACK_TOP};

    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat = SeccompTrapPlatform::with_registry(Arc::clone(&registry)).expect("plat");
    let p: &dyn Platform = &plat;

    let space_a = p.new_address_space().expect("space_a");
    let space_b = p.new_address_space().expect("space_b");
    let mem = host.alloc_backing(PAGE_SIZE as usize).expect("mem");
    write_region_bytes(mem.base, 0, &CODE_GETPID);
    for space in [space_a, space_b] {
        map_backing(
            p,
            space,
            CODE_VA,
            mem.id,
            0,
            PAGE_SIZE,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
    }

    let vcpu1 = p.new_vcpu(&VcpuConfig::default()).expect("vcpu1");
    let vcpu2 = p.new_vcpu(&VcpuConfig::default()).expect("vcpu2");

    // Run vcpu1 in space_a -> thread 0 is owned by vcpu1.
    let mut regs = X86_64::init_user_regs(CODE_VA, STACK_TOP);
    assert_eq!(p.run(vcpu1, space_a, &mut regs), Ok(Exit::Syscall));
    let threads_before = plat.debug_vcpu_threads(space_a);
    assert_eq!(threads_before.len(), 1);

    // Reset vcpu1: releases thread 0 ownership so vcpu2 reuses thread 0 instead of spawning thread 1.
    p.reset_vcpu(vcpu1).expect("reset vcpu1");
    let mut regs2 = X86_64::init_user_regs(CODE_VA, STACK_TOP);
    assert_eq!(p.run(vcpu2, space_a, &mut regs2), Ok(Exit::Syscall));
    let threads_after = plat.debug_vcpu_threads(space_a);
    assert_eq!(
        threads_after, threads_before,
        "vcpu2 must reuse space_a's released thread 0 rather than spawning a second stub thread"
    );

    // Reset vcpu2, destroy space_a, then run vcpu1 cleanly in space_b.
    p.reset_vcpu(vcpu2).expect("reset vcpu2");
    p.destroy_address_space(space_a).expect("destroy space_a");

    let mut regs_b = X86_64::init_user_regs(CODE_VA, STACK_TOP);
    assert_eq!(p.run(vcpu1, space_b, &mut regs_b), Ok(Exit::Syscall));
    assert_eq!(regs_b.orig_rax, syscall::SYS_GETPID);

    p.destroy_vcpu(vcpu2).expect("destroy vcpu2");
    p.destroy_vcpu(vcpu1).expect("destroy vcpu1");
    p.destroy_address_space(space_b).expect("destroy space_b");
    drop(plat);
    host.release_region(mem.id).expect("release mem");
}

#[test]
fn systrap_x86_64_reset_vcpu_fp_isolation_across_spaces() {
    use systrap_reset_helpers::{CODE_FP_ADD, CODE_VA, STACK_TOP, fp_from_image, make_fp};

    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat = SeccompTrapPlatform::with_registry(Arc::clone(&registry)).expect("plat");
    let p: &dyn Platform = &plat;

    let space_a = p.new_address_space().expect("space_a");
    let space_b = p.new_address_space().expect("space_b");
    let mem = host.alloc_backing(PAGE_SIZE as usize).expect("mem");
    write_region_bytes(mem.base, 0, &CODE_FP_ADD);
    for space in [space_a, space_b] {
        map_backing(
            p,
            space,
            CODE_VA,
            mem.id,
            0,
            PAGE_SIZE,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
    }

    let vcpu = p.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let mut out = [0u8; FP_BUF];

    // 1. Run in A with FP image X, leaving X' live in A's stub thread.
    let fp_x = make_fp(0xaaaa_0000, [100, 200], [300, 400], 0x1f80);
    p.set_fp_state(vcpu, &fx_image(p, &fp_x)).expect("set fp X");
    let mut regs = X86_64::init_user_regs(CODE_VA, STACK_TOP);
    assert_eq!(p.run(vcpu, space_a, &mut regs), Ok(Exit::Syscall));

    // 2. Reset, set Y, run in B then directly in A (no intervening get_fp_state).
    p.reset_vcpu(vcpu).expect("reset_vcpu 1");
    let fp_y = make_fp(0xbbbb_0000, [10, 20], [30, 40], 0x3f80);
    p.set_fp_state(vcpu, &fx_image(p, &fp_y)).expect("set fp Y");
    regs = X86_64::init_user_regs(CODE_VA, STACK_TOP);
    assert_eq!(p.run(vcpu, space_b, &mut regs), Ok(Exit::Syscall));
    regs = X86_64::init_user_regs(CODE_VA, STACK_TOP);
    assert_eq!(p.run(vcpu, space_a, &mut regs), Ok(Exit::Syscall));

    p.get_fp_state(vcpu, &mut out).expect("get fp after B->A");
    let got = fp_from_image(&out);
    assert_eq!(got.xmm_space[0], [70, 100]);
    assert_eq!(got.xmm_space[2], [100, 140]);
    for i in [1usize].into_iter().chain(3..16) {
        assert_eq!(got.xmm_space[i], fp_y.xmm_space[i], "xmm{i} mismatch");
    }
    assert_eq!(got.mxcsr, fp_y.mxcsr);

    // 3. Reset, destroy A, then get_fp_state + set_fp_state + run in B must succeed.
    p.reset_vcpu(vcpu).expect("reset_vcpu 2");
    p.destroy_address_space(space_a).expect("destroy space_a");
    p.get_fp_state(vcpu, &mut out)
        .expect("get_fp_state after destroy A");
    let fp_y2 = make_fp(0xcccc_0000, [1, 2], [3, 4], 0x1f80);
    p.set_fp_state(vcpu, &fx_image(p, &fp_y2))
        .expect("set fp Y2");
    regs = X86_64::init_user_regs(CODE_VA, STACK_TOP);
    assert_eq!(p.run(vcpu, space_b, &mut regs), Ok(Exit::Syscall));
    p.get_fp_state(vcpu, &mut out).expect("get fp after B");
    let got2 = fp_from_image(&out);
    assert_eq!(got2.xmm_space[0], [4, 6]);
    assert_eq!(got2.xmm_space[2], [7, 10]);
    assert_eq!(got2.xmm_space[15], fp_y2.xmm_space[15]);

    p.destroy_vcpu(vcpu).expect("destroy_vcpu");
    p.destroy_address_space(space_b).expect("destroy space_b");
    drop(plat);
    host.release_region(mem.id).expect("release mem");
}

#[test]
fn systrap_x86_64_reset_vcpu_reuse_200_no_thread_or_fd_leak() {
    use systrap_reset_helpers::{CODE_GETPID, CODE_VA, STACK_TOP};

    const HELPER_ENV: &str = "RVISOR_SYSTRAP_RESET_LEAK_HELPER";
    const DEADLINE_SECS: u64 = 60;

    if std::env::var_os(HELPER_ENV).is_none() {
        struct ChildGuard(Option<std::process::Child>);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                if let Some(mut c) = self.0.take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
            }
        }
        let exe = std::env::current_exe().expect("current_exe");
        let child = std::process::Command::new(exe)
            .env(HELPER_ENV, "1")
            .args([
                "--exact",
                "systrap_x86_64_reset_vcpu_reuse_200_no_thread_or_fd_leak",
                "--test-threads=1",
                "--nocapture",
            ])
            .spawn()
            .expect("spawn isolated helper");
        let mut guard = ChildGuard(Some(child));
        let deadline = Instant::now() + Duration::from_secs(DEADLINE_SECS);
        let status = loop {
            if let Some(st) = guard
                .0
                .as_mut()
                .expect("child")
                .try_wait()
                .expect("try_wait")
            {
                guard.0 = None;
                break st;
            }
            assert!(
                Instant::now() < deadline,
                "isolated leak-check helper timed out after {DEADLINE_SECS}s"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(
            status.success(),
            "isolated leak-check helper failed: {status}"
        );
        return;
    }

    let count_dir = |path: &str| -> usize {
        fs::read_dir(path)
            .expect("read_dir")
            .filter_map(Result::ok)
            .count()
    };

    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    // Disable background stub pool refill thread fluctuation during the tight leak check.
    let cfg = SeccompTrapConfig {
        stub_pool_size: 0,
        ..Default::default()
    };
    let plat =
        SeccompTrapPlatform::with_registry_and_config(Arc::clone(&registry), cfg).expect("plat");
    let p: &dyn Platform = &plat;

    let space_a = p.new_address_space().expect("space_a");
    let space_b = p.new_address_space().expect("space_b");
    let mem = host.alloc_backing(PAGE_SIZE as usize).expect("mem");
    write_region_bytes(mem.base, 0, &CODE_GETPID);
    for space in [space_a, space_b] {
        map_backing(
            p,
            space,
            CODE_VA,
            mem.id,
            0,
            PAGE_SIZE,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
    }

    let vcpu = p.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let init_fp = fx_image(p, &FpState::default());

    // Warm up past `DEFAULT_PATCH_THRESHOLD` per space so the lazy per-space
    // usertrap memfd is allocated before snapshotting `/proc/self/fd`.
    let warmup_per_space = usize::try_from(SeccompTrapConfig::DEFAULT_PATCH_THRESHOLD)
        .expect("threshold fits usize")
        + 2;
    for _ in 0..warmup_per_space {
        for space in [space_a, space_b] {
            p.set_fp_state(vcpu, &init_fp).expect("warmup set_fp");
            let mut regs = X86_64::init_user_regs(CODE_VA, STACK_TOP);
            assert_eq!(p.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
            p.reset_vcpu(vcpu).expect("warmup reset");
        }
    }

    let tasks_before = count_dir("/proc/self/task");
    let fds_before = count_dir("/proc/self/fd");
    let deadline = Instant::now() + Duration::from_secs(DEADLINE_SECS);

    for i in 0..200u64 {
        assert!(
            Instant::now() < deadline,
            "200-iter reuse loop exceeded {DEADLINE_SECS}s at iter {i}"
        );
        let space = if i % 2 == 0 { space_a } else { space_b };
        p.set_fp_state(vcpu, &init_fp).expect("set_fp");
        let mut regs = X86_64::init_user_regs(CODE_VA, STACK_TOP);
        regs.rbx = 0x7700 + i;
        assert_eq!(p.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        assert_eq!(regs.orig_rax, syscall::SYS_GETPID);
        assert_eq!(regs.rbx, 0x7700 + i);
        p.reset_vcpu(vcpu).expect("reset_vcpu");
    }

    assert_eq!(plat.debug_vcpu_threads(space_a).len(), 1);
    assert_eq!(plat.debug_vcpu_threads(space_b).len(), 1);

    let tasks_after = count_dir("/proc/self/task");
    let fds_after = count_dir("/proc/self/fd");
    assert!(
        tasks_after <= tasks_before,
        "thread leak: before={tasks_before}, after={tasks_after}"
    );
    assert!(
        fds_after <= fds_before,
        "fd leak: before={fds_before}, after={fds_after}"
    );

    p.destroy_vcpu(vcpu).expect("destroy_vcpu");
    p.destroy_address_space(space_b).expect("destroy space_b");
    p.destroy_address_space(space_a).expect("destroy space_a");
    drop(plat);
    host.release_region(mem.id).expect("release mem");
}

#[test]
fn systrap_x86_64_reset_vcpu_concurrent_shared_private_and_space_churn() {
    use systrap_reset_helpers::{CODE_GETPID, CODE_VA, STACK_TOP, join_within};

    const WORKERS: usize = 4;
    const ROUNDS: u64 = 16;
    const DEADLINE_SECS: u64 = 60;

    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat = Arc::new(SeccompTrapPlatform::with_registry(Arc::clone(&registry)).expect("plat"));

    let mem = host.alloc_backing(PAGE_SIZE as usize).expect("mem");
    write_region_bytes(mem.base, 0, &CODE_GETPID);

    let shared_space = plat.new_address_space().expect("shared_space");
    map_backing(
        plat.as_ref(),
        shared_space,
        CODE_VA,
        mem.id,
        0,
        PAGE_SIZE,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map shared");

    let mut priv_spaces = Vec::with_capacity(WORKERS);
    let mut vcpus = Vec::with_capacity(WORKERS);
    for _ in 0..WORKERS {
        let s = plat.new_address_space().expect("priv_space");
        map_backing(
            plat.as_ref(),
            s,
            CODE_VA,
            mem.id,
            0,
            PAGE_SIZE,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map priv");
        priv_spaces.push(s);
        vcpus.push(plat.new_vcpu(&VcpuConfig::default()).expect("vcpu"));
    }

    let deadline = Instant::now() + Duration::from_secs(DEADLINE_SECS);
    let barrier = Arc::new(Barrier::new(WORKERS + 1));
    let done = Arc::new(AtomicBool::new(false));

    struct ChurnGuard {
        done: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<u64>>,
    }
    impl ChurnGuard {
        fn stop_and_join(mut self) -> u64 {
            self.done.store(true, Ordering::Release);
            let h = self.handle.take().expect("churn handle");
            join_within(h, DEADLINE_SECS, "space churn thread")
        }
    }
    impl Drop for ChurnGuard {
        fn drop(&mut self) {
            self.done.store(true, Ordering::Release);
            if let Some(h) = self.handle.take() {
                if std::thread::panicking() {
                    let dl = Instant::now() + Duration::from_secs(DEADLINE_SECS);
                    while !h.is_finished() && Instant::now() < dl {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    if h.is_finished() {
                        let _ = h.join();
                    }
                } else {
                    let _ = join_within(h, DEADLINE_SECS, "space churn thread");
                }
            }
        }
    }

    let churn_plat = Arc::clone(&plat);
    let churn_bar = Arc::clone(&barrier);
    let churn_done = Arc::clone(&done);
    let churn_guard = ChurnGuard {
        done: Arc::clone(&done),
        handle: Some(std::thread::spawn(move || {
            churn_bar.wait();
            let mut created = 0u64;
            loop {
                assert!(Instant::now() < deadline, "churn timed out after {created}");
                let s = churn_plat.new_address_space().expect("churn new space");
                churn_plat
                    .destroy_address_space(s)
                    .expect("churn destroy space");
                created += 1;
                if churn_done.load(Ordering::Acquire) {
                    break;
                }
            }
            created
        })),
    };

    let mut handles = Vec::with_capacity(WORKERS);
    for w in 0..WORKERS {
        let plat = Arc::clone(&plat);
        let bar = Arc::clone(&barrier);
        let vcpu = vcpus[w];
        let priv_space = priv_spaces[w];
        handles.push(std::thread::spawn(move || {
            bar.wait();
            for round in 0..ROUNDS {
                assert!(Instant::now() < deadline, "worker {w} timed out at {round}");
                let mut regs = X86_64::init_user_regs(CODE_VA, STACK_TOP);
                regs.rbx = ((w as u64) << 16) | round;
                assert_eq!(plat.run(vcpu, shared_space, &mut regs), Ok(Exit::Syscall));
                assert_eq!(regs.orig_rax, syscall::SYS_GETPID);
                assert_eq!(regs.rbx, ((w as u64) << 16) | round);
                plat.reset_vcpu(vcpu).expect("reset after shared");

                let mut regs = X86_64::init_user_regs(CODE_VA, STACK_TOP);
                regs.rbx = ((w as u64) << 16) | round | 0x8000;
                assert_eq!(plat.run(vcpu, priv_space, &mut regs), Ok(Exit::Syscall));
                assert_eq!(regs.orig_rax, syscall::SYS_GETPID);
                assert_eq!(regs.rbx, ((w as u64) << 16) | round | 0x8000);
                plat.reset_vcpu(vcpu).expect("reset after private");
            }
        }));
    }

    for (w, h) in handles.into_iter().enumerate() {
        join_within(h, DEADLINE_SECS, &format!("worker {w}"));
    }
    let churned = churn_guard.stop_and_join();
    assert!(churned > 0);

    for vcpu in vcpus {
        plat.destroy_vcpu(vcpu).expect("destroy vcpu");
    }
    for s in priv_spaces {
        plat.destroy_address_space(s).expect("destroy priv");
    }
    plat.destroy_address_space(shared_space)
        .expect("destroy shared");
    drop(plat);
    host.release_region(mem.id).expect("release mem");
}
