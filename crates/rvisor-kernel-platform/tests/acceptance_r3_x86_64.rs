//! Acceptance tests for Linux x86-64 `PtracePlatform`.

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use std::fs::{self, File};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_kernel_abi::signal::{SI_KERNEL, SIGFPE, SIGILL, SIGSEGV, SIGTRAP};
use rvisor_kernel_arch::x86_64::{
    FXSAVE_FP_LAYOUT, FpState, PAGE_SIZE, SIGRETURN_TRAMPOLINE, X86_64, X86_64_LAYOUT, eflags,
    syscall,
};
use rvisor_kernel_arch::{Arch, ArchKind};
use rvisor_kernel_core::{
    Access, CacheMode, DeviceRange, Exit, ExtentRun, GuestRange, Host, MapSource, Platform,
    PlatformError, Prot, RegionId, SpaceId, VcpuConfig, VcpuId,
};
use rvisor_kernel_platform::{BackingRegistry, LinuxHost, PtracePlatform};

/// Bytes enough for any platform's `get_fp_state`.
const FP_BUF: usize = 4096;

/// `fp` as an image of `plat`'s FP layout: x87 and SSE from `fp`, the rest initial.
fn fx_image<P: Platform + ?Sized>(plat: &P, fp: &FpState) -> Vec<u8> {
    rvisor_kernel_arch::x86_64::xsave_image(fp, None, plat.caps().fp_state.size as usize)
}

const PAGE: usize = PAGE_SIZE as usize;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let pid = std::process::id();
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rvisor-ptrace-x86-{pid}-{seq}"));
        fs::create_dir_all(&path).expect("create unique temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Copy `bytes` into a host region at `offset`.
fn write_host_bytes(base: usize, offset: usize, bytes: &[u8]) {
    // SAFETY: Caller passes an active host region base with sufficient length.
    unsafe {
        let dst = (base + offset) as *mut u8;
        core::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len());
    }
}

/// Read `len` bytes from a host region at `offset`.
fn read_host_bytes(base: usize, offset: usize, len: usize) -> Vec<u8> {
    let mut out = vec![0u8; len];
    // SAFETY: Caller passes an active host region base with sufficient length.
    unsafe {
        let src = (base + offset) as *const u8;
        core::ptr::copy_nonoverlapping(src, out.as_mut_ptr(), len);
    }
    out
}

/// Map a 1-page shareable backing at `guest_addr` with `prot`.
fn map_page(
    plat: &dyn Platform,
    space: SpaceId,
    region: RegionId,
    guest_addr: u64,
    prot: Prot,
) -> Result<(), PlatformError> {
    plat.map(
        space,
        GuestRange::new(guest_addr, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region,
            offset: 0,
            len: PAGE_SIZE,
        }),
        prot,
    )
}

/// Verify `/proc/<pid>` is completely gone (not live and not a `Z` zombie).
fn assert_pid_reaped(pid: i32) {
    let proc_dir = format!("/proc/{pid}");
    let stat_path = format!("/proc/{pid}/stat");
    assert!(
        !std::path::Path::new(&proc_dir).exists(),
        "stub PID {pid} still exists in /proc (stat: {:?})",
        fs::read_to_string(&stat_path)
    );
}

#[test]
fn x86_64_ptrace_syscall_trap_args_fs_base_tls_and_resume() {
    let host = LinuxHost::new();
    let plat = PtracePlatform::new().expect("PtracePlatform::new");
    let dyn_plat: &dyn Platform = &plat;

    let space = dyn_plat.new_address_space().expect("new_address_space");
    let vcpu = dyn_plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    let code_reg = host.alloc_backing(PAGE).expect("alloc code backing");
    let tls_reg = host.alloc_backing(PAGE).expect("alloc tls backing");
    let stack_reg = host.alloc_backing(PAGE).expect("alloc stack backing");

    // Guest code:
    //   movq %fs:0, %r12     ; 64 4c 8b 24 25 00 00 00 00 (9 bytes)
    //   syscall              ; 0f 05                      (2 bytes, rip after = +11)
    //   addq $1, %rax        ; 48 83 c0 01                (4 bytes)
    //   syscall              ; 0f 05                      (2 bytes, rip after = +17)
    let code: &[u8] = &[
        0x64, 0x4c, 0x8b, 0x24, 0x25, 0x00, 0x00, 0x00, 0x00, // movq %fs:0, %r12
        0x0f, 0x05, // syscall #1
        0x48, 0x83, 0xc0, 0x01, // addq $1, %rax
        0x0f, 0x05, // syscall #2
    ];
    write_host_bytes(code_reg.base, 0, code);

    let tls_canary: u64 = 0xDEAD_BEEF_CAFE_BABE;
    write_host_bytes(tls_reg.base, 0, &tls_canary.to_le_bytes());

    let code_addr = 0x0000_0000_0040_0000u64;
    let tls_addr = 0x0000_0000_0050_0000u64;
    let stack_addr = 0x0000_0000_0060_0000u64;

    map_page(
        dyn_plat,
        space,
        code_reg.id,
        code_addr,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    map_page(dyn_plat, space, tls_reg.id, tls_addr, Prot::READ).expect("map tls");
    map_page(
        dyn_plat,
        space,
        stack_reg.id,
        stack_addr,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack");

    let mut regs = X86_64::init_user_regs(code_addr, stack_addr + PAGE_SIZE);
    regs.rax = syscall::SYS_WRITE;
    regs.rdi = 0x1111_2222_3333_4444;
    regs.rsi = 0x5555_6666_7777_8888;
    regs.rdx = 0x9999_aaaa_bbbb_cccc;
    regs.r10 = 0xdddd_eeee_ffff_0001;
    regs.r8 = 0x0123_4567_89ab_cdef;
    regs.r9 = 0xfedc_ba98_7654_3210;
    X86_64::set_tls(&mut regs, tls_addr);
    regs.gs_base = tls_addr + 0x100;

    let exit1 = dyn_plat
        .run(vcpu, space, &mut regs)
        .expect("run syscall #1");
    assert_eq!(exit1, Exit::Syscall);
    assert_eq!(X86_64::syscall_nr(&regs), syscall::SYS_WRITE);
    assert_eq!(regs.rax, syscall::SYS_WRITE);
    assert_eq!(regs.orig_rax, syscall::SYS_WRITE);
    assert_eq!(
        X86_64::syscall_args(&regs),
        [
            0x1111_2222_3333_4444,
            0x5555_6666_7777_8888,
            0x9999_aaaa_bbbb_cccc,
            0xdddd_eeee_ffff_0001,
            0x0123_4567_89ab_cdef,
            0xfedc_ba98_7654_3210,
        ]
    );
    assert_eq!(
        regs.r12, tls_canary,
        "guest %fs:0 read must observe fs_base"
    );
    assert_eq!(X86_64::tls(&regs), tls_addr, "fs_base must be preserved");
    assert_eq!(regs.gs_base, tls_addr + 0x100, "gs_base must be preserved");
    assert_eq!(regs.rip, code_addr + 11);

    // Return -512 (-ERESTARTSYS) from syscall #1 to ensure Linux host restart logic
    // does NOT rewind rip or alter rax on resume.
    let synthetic_ret = (-512i64) as u64;
    X86_64::set_syscall_ret(&mut regs, synthetic_ret);

    let exit2 = dyn_plat
        .run(vcpu, space, &mut regs)
        .expect("run syscall #2");
    assert_eq!(exit2, Exit::Syscall);
    assert_eq!(regs.rip, code_addr + 17);
    assert_eq!(regs.orig_rax, synthetic_ret.wrapping_add(1));
    assert_eq!(regs.rax, synthetic_ret.wrapping_add(1));
    assert_eq!(regs.fs_base, tls_addr);

    dyn_plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    dyn_plat
        .destroy_address_space(space)
        .expect("destroy_address_space");
}

#[test]
fn x86_64_ptrace_fp_state_round_trip_and_sse_execution() {
    let host = LinuxHost::new();
    let plat = PtracePlatform::new().expect("PtracePlatform::new");
    let dyn_plat: &dyn Platform = &plat;

    let space = dyn_plat.new_address_space().expect("new_address_space");
    let vcpu = dyn_plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    // Buffer-size validation (< 512 must return InvalidArgument).
    let mut small = [0u8; 511];
    assert_eq!(
        dyn_plat.get_fp_state(vcpu, &mut small),
        Err(PlatformError::InvalidArgument)
    );
    assert_eq!(
        dyn_plat.set_fp_state(vcpu, &small),
        Err(PlatformError::InvalidArgument)
    );

    let code_reg = host.alloc_backing(PAGE).expect("alloc code backing");
    let data_reg = host.alloc_backing(PAGE).expect("alloc data backing");

    // Guest SSE code:
    //   paddq  %xmm1, %xmm0     ; 66 0f d4 c1  (xmm0 += xmm1 as two u64 lanes)
    //   movdqu %xmm0, (%rdi)    ; f3 0f 7f 07  (store updated xmm0 to [rdi])
    //   syscall                 ; 0f 05
    //   paddq  %xmm1, %xmm0     ; 66 0f d4 c1  (second run without set_fp_state!)
    //   syscall                 ; 0f 05
    let code: &[u8] = &[
        0x66, 0x0f, 0xd4, 0xc1, // paddq %xmm1, %xmm0
        0xf3, 0x0f, 0x7f, 0x07, // movdqu %xmm0, (%rdi)
        0x0f, 0x05, // syscall #1
        0x66, 0x0f, 0xd4, 0xc1, // paddq %xmm1, %xmm0
        0x0f, 0x05, // syscall #2
    ];
    write_host_bytes(code_reg.base, 0, code);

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
    .expect("map data");

    // Populate distinct values across XMM registers BEFORE first run().
    let mut fp_in = FpState::default_user();
    fp_in.xmm_space[0] = [0x0000_0000_0000_1000, 0x0000_0000_0000_2000];
    fp_in.xmm_space[1] = [0x0000_0000_0000_002a, 0x0000_0000_0000_0099];
    fp_in.xmm_space[7] = [0x1122_3344_5566_7788, 0x99aa_bbcc_ddee_ff00];
    fp_in.xmm_space[15] = [0xcafe_babe_dead_beef, 0x0102_0304_0506_0708];

    let fp_in_bytes = fx_image(dyn_plat, &fp_in);
    dyn_plat
        .set_fp_state(vcpu, &fp_in_bytes)
        .expect("set_fp_state before run");

    let mut regs = X86_64::init_user_regs(code_addr, data_addr + PAGE_SIZE);
    regs.rdi = data_addr;
    regs.rax = syscall::SYS_GETPID;

    assert_eq!(dyn_plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));

    // Verify guest stored updated xmm0 into guest memory.
    let mem_xmm0 = read_host_bytes(data_reg.base, 0, 16);
    let expected_lane0 = 0x102au64;
    let expected_lane1 = 0x2099u64;
    assert_eq!(
        u64::from_le_bytes(mem_xmm0[0..8].try_into().unwrap()),
        expected_lane0
    );
    assert_eq!(
        u64::from_le_bytes(mem_xmm0[8..16].try_into().unwrap()),
        expected_lane1
    );

    // Verify get_fp_state sees exact updated xmm0 and preserved xmm1/xmm7/xmm15.
    let mut fp_out_bytes = vec![0u8; FP_BUF];
    dyn_plat
        .get_fp_state(vcpu, &mut fp_out_bytes)
        .expect("get_fp_state after run #1");
    let fp_out = FpState::from_le_bytes(fp_out_bytes[..FpState::FXSAVE_SIZE].try_into().unwrap());
    assert_eq!(fp_out.xmm_space[0], [expected_lane0, expected_lane1]);
    assert_eq!(fp_out.xmm_space[1], fp_in.xmm_space[1]);
    assert_eq!(fp_out.xmm_space[7], fp_in.xmm_space[7]);
    assert_eq!(fp_out.xmm_space[15], fp_in.xmm_space[15]);

    // Verify an intervening protect() + second run() preserves live SSE state without set_fp_state.
    dyn_plat
        .protect(space, GuestRange::new(data_addr, PAGE_SIZE), Prot::READ)
        .expect("protect data RO");
    assert_eq!(dyn_plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));

    dyn_plat
        .get_fp_state(vcpu, &mut fp_out_bytes)
        .expect("get_fp_state after run #2");
    let fp_out2 = FpState::from_le_bytes(fp_out_bytes[..FpState::FXSAVE_SIZE].try_into().unwrap());
    assert_eq!(
        fp_out2.xmm_space[0],
        [expected_lane0 + 0x2a, expected_lane1 + 0x99]
    );
    assert_eq!(fp_out2.xmm_space[7], fp_in.xmm_space[7]);
    assert_eq!(fp_out2.xmm_space[15], fp_in.xmm_space[15]);

    dyn_plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    dyn_plat
        .destroy_address_space(space)
        .expect("destroy_address_space");
}

#[test]
fn x86_64_ptrace_fault_addresses_and_synchronous_signals() {
    let host = LinuxHost::new();
    let plat = PtracePlatform::new().expect("PtracePlatform::new");
    let dyn_plat: &dyn Platform = &plat;

    let space = dyn_plat.new_address_space().expect("new_address_space");
    let vcpu = dyn_plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    let code_reg = host.alloc_backing(PAGE).expect("alloc code backing");
    let code_addr = 0x0000_0000_0040_0000u64;

    // Snippet layout inside code page:
    //   +0x00: movq (%rdi), %rax   ; 48 8b 07   (data fault)
    //   +0x10: ud2                 ; 0f 0b      (SIGILL)
    //   +0x20: int3                ; cc         (SIGTRAP)
    //   +0x30: xor %edx,%edx; xor %eax,%eax; xor %ecx,%ecx; div %ecx (SIGFPE)
    write_host_bytes(code_reg.base, 0x00, &[0x48, 0x8b, 0x07]);
    write_host_bytes(code_reg.base, 0x10, &[0x0f, 0x0b]);
    write_host_bytes(code_reg.base, 0x20, &[0xcc]);
    write_host_bytes(
        code_reg.base,
        0x30,
        &[0x31, 0xd2, 0x31, 0xc0, 0x31, 0xc9, 0xf7, 0xf1],
    );

    map_page(
        dyn_plat,
        space,
        code_reg.id,
        code_addr,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");

    // 1. Unmapped data dereference -> Exit::Fault with exact faulting address.
    let unmapped_data = 0x0000_0000_1234_5678u64;
    let mut regs = X86_64::init_user_regs(code_addr, 0x0000_0000_0070_0000);
    regs.rdi = unmapped_data;
    assert_eq!(
        dyn_plat.run(vcpu, space, &mut regs),
        Ok(Exit::Fault {
            addr: unmapped_data,
            access: Access::UNKNOWN,
        })
    );
    assert_eq!(regs.rip, code_addr);

    // 2. Unmapped instruction fetch -> Exit::Fault with Access::UNKNOWN
    //    (matching caps().precise_fault_access == false).
    let unmapped_pc = 0x0000_0000_2345_6000u64;
    regs.rip = unmapped_pc;
    assert_eq!(
        dyn_plat.run(vcpu, space, &mut regs),
        Ok(Exit::Fault {
            addr: unmapped_pc,
            access: Access::UNKNOWN,
        })
    );

    // 3. ud2 -> Exit::Signal(SIGILL) with exact addr.
    regs.rip = code_addr + 0x10;
    match dyn_plat.run(vcpu, space, &mut regs).expect("run ud2") {
        Exit::Signal(info) => {
            assert_eq!(info.signo, SIGILL);
            assert!(
                info.code > 0,
                "expected kernel si_code > 0, got {}",
                info.code
            );
            assert_eq!(info.addr, code_addr + 0x10);
        }
        other => panic!("expected Exit::Signal(SIGILL), got {other:?}"),
    }

    // 4. int3 -> Exit::Signal(SIGTRAP).
    regs.rip = code_addr + 0x20;
    match dyn_plat.run(vcpu, space, &mut regs).expect("run int3") {
        Exit::Signal(info) => {
            assert_eq!(info.signo, SIGTRAP);
            assert!(
                info.code > 0,
                "expected kernel si_code > 0, got {}",
                info.code
            );
        }
        other => panic!("expected Exit::Signal(SIGTRAP), got {other:?}"),
    }
    assert_eq!(regs.rip, code_addr + 0x21);

    // 5. div by zero -> Exit::Signal(SIGFPE).
    regs.rip = code_addr + 0x30;
    match dyn_plat.run(vcpu, space, &mut regs).expect("run div0") {
        Exit::Signal(info) => {
            assert_eq!(info.signo, SIGFPE);
            assert!(info.code > 0);
            assert_eq!(info.addr, code_addr + 0x36);
        }
        other => panic!("expected Exit::Signal(SIGFPE), got {other:?}"),
    }

    dyn_plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    dyn_plat
        .destroy_address_space(space)
        .expect("destroy_address_space");
}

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
    let tmp = TempDir::new();
    let ro_path = tmp.0.join("ro.bin");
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
fn x86_64_ptrace_kick_prelatched_inflight_and_thread_pinning() {
    let host = LinuxHost::new();
    let plat = Arc::new(PtracePlatform::new().expect("PtracePlatform::new"));

    let space = plat.new_address_space().expect("new_address_space");
    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    let code_reg = host.alloc_backing(PAGE).expect("alloc code");
    let data_reg = host.alloc_backing(PAGE).expect("alloc shared counter");
    let code_addr = 0x0000_0000_0040_0000u64;
    let data_addr = 0x0000_0000_0050_0000u64;

    // +0x00: incq %rbx    ; 48 ff c3  (incremented first so counter > 0 => rbx > 0)
    // +0x03: incq (%rdi)  ; 48 ff 07  (shared-memory progress counter visible to host)
    // +0x06: jmp -8       ; eb f8     (loops tightly at +0x00..+0x08)
    // +0x08: syscall      ; 0f 05
    write_host_bytes(
        code_reg.base,
        0x00,
        &[0x48, 0xff, 0xc3, 0x48, 0xff, 0x07, 0xeb, 0xf8],
    );
    write_host_bytes(code_reg.base, 0x08, &[0x0f, 0x05]);

    map_page(
        plat.as_ref(),
        space,
        code_reg.id,
        code_addr,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    map_page(
        plat.as_ref(),
        space,
        data_reg.id,
        data_addr,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map shared counter");

    // 1. Cross-thread pinning check (vcpu_thread_movable == false).
    assert!(!plat.caps().vcpu_thread_movable);
    let plat_other = Arc::clone(&plat);
    let cross_thread_res = thread::spawn(move || {
        let mut regs = X86_64::init_user_regs(code_addr + 8, 0x60_0000);
        let run_err = plat_other.run(vcpu, space, &mut regs);
        let mut fp = vec![0u8; FP_BUF];
        let get_fp_err = plat_other.get_fp_state(vcpu, &mut fp);
        let set_fp_err = plat_other.set_fp_state(vcpu, &fp);
        let destroy_err = plat_other.destroy_vcpu(vcpu);
        (run_err, get_fp_err, set_fp_err, destroy_err)
    })
    .join()
    .expect("join cross-thread check");
    assert_eq!(cross_thread_res.0, Err(PlatformError::InvalidArgument));
    assert_eq!(cross_thread_res.1, Err(PlatformError::InvalidArgument));
    assert_eq!(cross_thread_res.2, Err(PlatformError::InvalidArgument));
    assert_eq!(cross_thread_res.3, Err(PlatformError::InvalidArgument));

    // 2. Pre-latched kick BEFORE run() must return Exit::Kicked immediately without touching regs.
    plat.kick(vcpu).expect("pre-latched kick");
    let mut regs = X86_64::init_user_regs(code_addr, 0x0000_0000_0060_0000);
    regs.rdi = data_addr;
    regs.rbx = 42;
    let pre_exit = plat.run(vcpu, space, &mut regs).expect("pre-latched run");
    assert_eq!(pre_exit, Exit::Kicked);
    assert_eq!(regs.rbx, 42, "pre-latched kick must not execute guest code");
    assert_eq!(regs.rip, code_addr);

    // 3. In-flight cross-thread kick synchronized deterministically via shared memory
    //    (zero timer/sleep assumptions): kicker waits until guest increments shared
    //    counter > 0 before issuing kick(), proving guest code ran in-flight.
    let counter_addr = data_reg.base;
    // SAFETY: `data_reg.base` is a page-aligned shared memfd page alive across `kicker.join()`.
    unsafe {
        (*(counter_addr as *const AtomicU64)).store(0, Ordering::Release);
    }
    let plat_kicker = Arc::clone(&plat);
    let kicker = thread::spawn(move || {
        // SAFETY: `counter_addr` stays mapped in `host` until after `kicker.join()`.
        let counter = unsafe { &*(counter_addr as *const AtomicU64) };
        // Kicks after the deadline too: `run` then returns and the `rbx` check below fails.
        let deadline = Instant::now() + Duration::from_secs(5);
        while counter.load(Ordering::Acquire) == 0 && Instant::now() < deadline {
            thread::yield_now();
        }
        plat_kicker.kick(vcpu).expect("in-flight kick");
    });

    regs.rdi = data_addr;
    regs.rbx = 0;
    regs.rip = code_addr;
    let t0 = Instant::now();
    let inflight_exit = plat.run(vcpu, space, &mut regs).expect("in-flight run");
    let elapsed = t0.elapsed();
    kicker.join().expect("join kicker");

    assert_eq!(inflight_exit, Exit::Kicked);
    assert!(
        elapsed < Duration::from_secs(2),
        "in-flight kick took too long: {elapsed:?}"
    );
    assert!(
        regs.rbx > 0,
        "guest loop must have executed before kick (rbx={})",
        regs.rbx
    );
    assert!(
        regs.rip >= code_addr && regs.rip < code_addr + 8,
        "guest rip {:#x} should remain inside loop",
        regs.rip
    );

    // 4. Subsequent run executes normally without any phantom second kick.
    regs.rip = code_addr + 8;
    regs.rax = syscall::SYS_GETPID;
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(regs.orig_rax, syscall::SYS_GETPID);

    // 5. Repeated tight kick/resume cycles verify zero lost wakeups and zero phantom kicks.
    for _ in 0..20 {
        let p = Arc::clone(&plat);
        let ready = Arc::new(AtomicBool::new(false));
        let ready_k = Arc::clone(&ready);
        let t = thread::spawn(move || {
            while !ready_k.load(Ordering::Acquire) {
                thread::yield_now();
            }
            p.kick(vcpu).expect("tight kick");
        });
        regs.rip = code_addr;
        ready.store(true, Ordering::Release);
        assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Kicked));
        t.join().expect("join tight kicker");

        // Follow-up syscall run must not observe a phantom duplicate kick.
        regs.rip = code_addr + 8;
        regs.rax = syscall::SYS_GETPID;
        assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    }

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space)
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

#[test]
fn x86_64_ptrace_clean_stub_teardown_and_zero_zombies() {
    let host = LinuxHost::new();
    let code_reg = host.alloc_backing(PAGE).expect("alloc code");
    write_host_bytes(code_reg.base, 0, &[0x0f, 0x05]); // syscall
    let code_addr = 0x0000_0000_0040_0000u64;

    // 1. Destroy vCPU first (keeping space alive for a second vCPU), then destroy space.
    let plat = PtracePlatform::new().expect("PtracePlatform::new");
    let space1 = plat.new_address_space().expect("space1");
    let pid1 = plat.stub_pid(space1).expect("pid1");
    map_page(
        &plat,
        space1,
        code_reg.id,
        code_addr,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map space1");

    let vcpu1 = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu1");
    let mut regs = X86_64::init_user_regs(code_addr, 0x50_0000);
    regs.rax = syscall::SYS_GETPID;
    assert_eq!(plat.run(vcpu1, space1, &mut regs), Ok(Exit::Syscall));

    // Destroying vcpu1 exits only its thread; space1 stays alive and usable by vcpu2.
    let tasks_before = fs::read_dir(format!("/proc/{pid1}/task"))
        .expect("read /proc/<pid1>/task")
        .count();
    assert_eq!(
        tasks_before, 2,
        "expected mm-control thread + 1 vcpu thread before destroy_vcpu"
    );

    plat.destroy_vcpu(vcpu1).expect("destroy vcpu1");
    assert_eq!(
        plat.destroy_vcpu(vcpu1),
        Err(PlatformError::InvalidArgument)
    );

    let tasks_after = fs::read_dir(format!("/proc/{pid1}/task"))
        .expect("read /proc/<pid1>/task after destroy_vcpu")
        .count();
    assert_eq!(
        tasks_after, 1,
        "destroyed vcpu thread must be reaped immediately while mm-control stays alive"
    );

    let vcpu2 = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu2");
    regs.rip = code_addr;
    assert_eq!(plat.run(vcpu2, space1, &mut regs), Ok(Exit::Syscall));

    // Switch vcpu2 from space1 to space2 while preserving live FP state across spaces,
    // then destroy space1 BEFORE destroying vcpu2.
    let mut fp_switch = FpState::default_user();
    fp_switch.xmm_space[3] = [0x1234_5678_9abc_def0, 0x0fed_cba9_8765_4321];
    plat.set_fp_state(vcpu2, &fx_image(&plat, &fp_switch))
        .expect("set_fp_state before space switch");

    let space2 = plat.new_address_space().expect("space2");
    let pid2 = plat.stub_pid(space2).expect("pid2");
    map_page(
        &plat,
        space2,
        code_reg.id,
        code_addr,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map space2");
    regs.rip = code_addr;
    assert_eq!(plat.run(vcpu2, space2, &mut regs), Ok(Exit::Syscall));

    let mut fp_after_switch = vec![0u8; FP_BUF];
    plat.get_fp_state(vcpu2, &mut fp_after_switch)
        .expect("get_fp_state after space switch");
    assert_eq!(
        FpState::from_le_bytes(fp_after_switch[..FpState::FXSAVE_SIZE].try_into().unwrap())
            .xmm_space[3],
        fp_switch.xmm_space[3],
        "FP state must survive vCPU migration across address spaces"
    );

    plat.destroy_address_space(space1).expect("destroy space1");
    assert_eq!(
        plat.destroy_address_space(space1),
        Err(PlatformError::InvalidArgument)
    );
    assert_pid_reaped(pid1);

    // Destroy space2 while vcpu2 is still attached, then destroy vcpu2.
    plat.destroy_address_space(space2).expect("destroy space2");
    assert_pid_reaped(pid2);
    assert_eq!(
        plat.run(vcpu2, space2, &mut regs),
        Err(PlatformError::InvalidArgument)
    );
    plat.destroy_vcpu(vcpu2)
        .expect("destroy vcpu2 after space2");

    // 2. Drop PtracePlatform with active spaces + attached vCPUs -> zero zombies left behind.
    let space3 = plat.new_address_space().expect("space3");
    let space4 = plat.new_address_space().expect("space4");
    let pid3 = plat.stub_pid(space3).expect("pid3");
    let pid4 = plat.stub_pid(space4).expect("pid4");
    assert_eq!(plat.live_stub_count(), 2);

    map_page(
        &plat,
        space3,
        code_reg.id,
        code_addr,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map space3");
    let vcpu3 = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu3");
    regs.rip = code_addr;
    assert_eq!(plat.run(vcpu3, space3, &mut regs), Ok(Exit::Syscall));

    drop(plat);
    assert_pid_reaped(pid3);
    assert_pid_reaped(pid4);
}

#[test]
fn x86_64_ptrace_concurrent_multi_vcpu_in_shared_space() {
    let host = LinuxHost::new();
    let plat = Arc::new(PtracePlatform::new().expect("PtracePlatform::new"));
    let space = plat.new_address_space().expect("new_address_space");

    let code_reg = host.alloc_backing(PAGE).expect("alloc code");
    let data_reg = host.alloc_backing(PAGE).expect("alloc data");

    // Each vCPU writes its own 64-bit tag to [rdi] and traps syscall 50 times:
    //   loop:
    //     incq (%rdi)    ; 48 ff 07
    //     movl $39, %eax ; b8 27 00 00 00
    //     syscall        ; 0f 05
    //     decq %rbx      ; 48 ff cb
    //     jnz loop       ; 75 f1 (-15 bytes)
    //     int3           ; cc
    let code: &[u8] = &[
        0x48, 0xff, 0x07, // incq (%rdi)
        0xb8, 0x27, 0x00, 0x00, 0x00, // movl $39, %eax
        0x0f, 0x05, // syscall
        0x48, 0xff, 0xcb, // decq %rbx
        0x75, 0xf1, // jnz loop (-15)
        0xcc, // int3
    ];
    write_host_bytes(code_reg.base, 0, code);

    let code_addr = 0x0000_0000_0040_0000u64;
    let data_addr = 0x0000_0000_0050_0000u64;
    map_page(
        plat.as_ref(),
        space,
        code_reg.id,
        code_addr,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    map_page(
        plat.as_ref(),
        space,
        data_reg.id,
        data_addr,
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map data");

    const ITERS: u64 = 50;
    let mut handles = Vec::new();
    for worker in 0..4u64 {
        let p = Arc::clone(&plat);
        handles.push(thread::spawn(move || {
            let vcpu = p.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
            let mut regs = X86_64::init_user_regs(code_addr, 0x60_0000);
            regs.rdi = data_addr + worker * 64;
            regs.rbx = ITERS;
            for _ in 0..ITERS {
                assert_eq!(p.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
                assert_eq!(regs.orig_rax, syscall::SYS_GETPID);
                regs.rax = worker;
            }
            match p.run(vcpu, space, &mut regs).expect("final trap") {
                Exit::Signal(info) => assert_eq!(info.signo, SIGTRAP),
                other => panic!("worker {worker}: expected SIGTRAP, got {other:?}"),
            }
            p.destroy_vcpu(vcpu).expect("destroy_vcpu");
        }));
    }
    for h in handles {
        h.join().expect("join vcpu worker");
    }

    for worker in 0..4usize {
        let bytes = read_host_bytes(data_reg.base, worker * 64, 8);
        assert_eq!(
            u64::from_le_bytes(bytes.try_into().unwrap()),
            ITERS,
            "worker {worker} counter mismatch"
        );
    }

    let pid = plat.stub_pid(space).expect("stub pid");
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
    assert_pid_reaped(pid);
}

#[test]
fn x86_64_ptrace_gp_fault_classified_as_signal_not_fault() {
    let host = LinuxHost::new();
    let plat = PtracePlatform::new().expect("PtracePlatform::new");
    let space = plat.new_address_space().expect("new_address_space");
    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    let code_reg = host.alloc_backing(PAGE).expect("alloc code");
    let code_addr = 0x0000_0000_0040_0000u64;

    // +0x00: hlt                 ; f4          (privileged instruction -> #GP, SIGSEGV/SI_KERNEL)
    // +0x10: movq (%rdi), %rax   ; 48 8b 07    (non-canonical addr -> #GP, SIGSEGV/SI_KERNEL)
    write_host_bytes(code_reg.base, 0x00, &[0xf4]);
    write_host_bytes(code_reg.base, 0x10, &[0x48, 0x8b, 0x07]);
    map_page(
        &plat,
        space,
        code_reg.id,
        code_addr,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");

    // 1. Privileged `hlt` must surface as Exit::Signal(SIGSEGV, SI_KERNEL), NOT Exit::Fault.
    let mut regs = X86_64::init_user_regs(code_addr, 0x0000_0000_0050_0000);
    match plat.run(vcpu, space, &mut regs).expect("run hlt") {
        Exit::Signal(info) => {
            assert_eq!(info.signo, SIGSEGV);
            assert_eq!(info.code, SI_KERNEL);
        }
        other => panic!("expected Exit::Signal(SIGSEGV, SI_KERNEL) for hlt, got {other:?}"),
    }
    assert_eq!(regs.rip, code_addr);

    // 2. Non-canonical memory reference also raises #GP (SIGSEGV/SI_KERNEL) -> Exit::Signal.
    // Use an address non-canonical on BOTH 4-level (LA48) and 5-level (LA57) x86-64 paging
    // (bits 56..63 != sign-extension of bit 56; `1 << 48` is canonical on LA57 hosts).
    regs.rip = code_addr + 0x10;
    regs.rdi = 0x1000_0000_0000_0000;
    match plat.run(vcpu, space, &mut regs).expect("run non-canonical") {
        Exit::Signal(info) => {
            assert_eq!(info.signo, SIGSEGV);
            assert_eq!(info.code, SI_KERNEL);
        }
        other => {
            panic!("expected Exit::Signal(SIGSEGV, SI_KERNEL) for non-canonical, got {other:?}")
        }
    }
    assert_eq!(regs.rip, code_addr + 0x10);

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
}

#[test]
fn x86_64_ptrace_singlestep_via_eflags_tf() {
    let host = LinuxHost::new();
    let plat = PtracePlatform::new().expect("PtracePlatform::new");
    let space = plat.new_address_space().expect("new_address_space");
    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    let code_reg = host.alloc_backing(PAGE).expect("alloc code");
    let code_addr = 0x0000_0000_0040_0000u64;

    // +0x00: nop            ; 90             (1 byte, rip -> +0x01)
    // +0x01: addq $7, %rax  ; 48 83 c0 07    (4 bytes, rip -> +0x05)
    // +0x05: syscall        ; 0f 05          (2 bytes, rip -> +0x07)
    write_host_bytes(
        code_reg.base,
        0x00,
        &[0x90, 0x48, 0x83, 0xc0, 0x07, 0x0f, 0x05],
    );
    map_page(
        &plat,
        space,
        code_reg.id,
        code_addr,
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");

    let mut regs = X86_64::init_user_regs(code_addr, 0x0000_0000_0050_0000);
    regs.rax = 100;
    regs.eflags |= eflags::TF;

    // Step 1: single-step across `nop` -> Exit::Signal(SIGTRAP), rip == code_addr + 1.
    match plat.run(vcpu, space, &mut regs).expect("singlestep #1") {
        Exit::Signal(info) => assert_eq!(info.signo, SIGTRAP),
        other => panic!("expected Exit::Signal(SIGTRAP) on singlestep #1, got {other:?}"),
    }
    assert_eq!(regs.rip, code_addr + 1);
    assert_eq!(regs.rax, 100);

    // Step 2: single-step across `addq $7, %rax` -> Exit::Signal(SIGTRAP), rip == code_addr + 5.
    regs.eflags |= eflags::TF;
    match plat.run(vcpu, space, &mut regs).expect("singlestep #2") {
        Exit::Signal(info) => assert_eq!(info.signo, SIGTRAP),
        other => panic!("expected Exit::Signal(SIGTRAP) on singlestep #2, got {other:?}"),
    }
    assert_eq!(regs.rip, code_addr + 5);
    assert_eq!(regs.rax, 107);

    // Step 3: clear TF and run normally -> hits `syscall`.
    regs.eflags &= !eflags::TF;
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(regs.orig_rax, 107);
    assert_eq!(regs.rax, 107);
    assert_eq!(regs.rip, code_addr + 7);

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
}

#[test]
fn x86_64_ptrace_concurrent_destroy_race_zero_deadlock_zero_zombie() {
    // Also exercise isolated `BackingRegistry` + `with_registry` + `registry()`.
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat = Arc::new(
        PtracePlatform::with_registry(Arc::clone(&registry))
            .expect("PtracePlatform::with_registry"),
    );
    assert!(Arc::ptr_eq(&plat.registry(), &registry));

    let code_reg = host.alloc_backing(PAGE).expect("alloc code");
    let data_reg = host.alloc_backing(PAGE).expect("alloc shared counter");
    let code_addr = 0x0000_0000_0040_0000u64;
    let data_addr = 0x0000_0000_0050_0000u64;

    // +0x00: incq (%rdi); jmp -5 (tight infinite loop updating shared memory)
    // +0x08: syscall
    write_host_bytes(code_reg.base, 0x00, &[0x48, 0xff, 0x07, 0xeb, 0xfb]);
    write_host_bytes(code_reg.base, 0x08, &[0x0f, 0x05]);

    const ROUNDS: usize = 30;

    // Case 1: `destroy_address_space` racing with an actively running guest spin loop.
    for _ in 0..ROUNDS {
        let space = plat.new_address_space().expect("space");
        let pid = plat.stub_pid(space).expect("stub pid");
        map_page(
            plat.as_ref(),
            space,
            code_reg.id,
            code_addr,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
        map_page(
            plat.as_ref(),
            space,
            data_reg.id,
            data_addr,
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map data");

        let counter_addr = data_reg.base;
        // SAFETY: `data_reg.base` is an aligned shared memfd page alive throughout the test.
        unsafe {
            (*(counter_addr as *const AtomicU64)).store(0, Ordering::Release);
        }

        let p_destroy = Arc::clone(&plat);
        let destroyer = thread::spawn(move || {
            // SAFETY: `counter_addr` stays mapped until after `destroyer.join()`.
            let counter = unsafe { &*(counter_addr as *const AtomicU64) };
            let deadline = Instant::now() + Duration::from_secs(5);
            while counter.load(Ordering::Acquire) == 0 && Instant::now() < deadline {
                thread::yield_now();
            }
            let guest_ran = counter.load(Ordering::Acquire) != 0;
            p_destroy
                .destroy_address_space(space)
                .expect("destroy space during run");
            assert!(guest_ran, "guest loop never ran before the destroy");
        });

        let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu");
        let mut regs = X86_64::init_user_regs(code_addr, 0x0000_0000_0060_0000);
        regs.rdi = data_addr;
        let run_res = plat.run(vcpu, space, &mut regs);
        assert!(
            run_res.is_err(),
            "run() on a destroyed space must terminate with an error, got {run_res:?}"
        );
        destroyer.join().expect("join destroyer");
        plat.destroy_vcpu(vcpu).expect("destroy vcpu after race");
        assert_pid_reaped(pid);
    }

    // Case 2: `destroy_address_space` racing simultaneously with `destroy_vcpu`.
    for _ in 0..ROUNDS {
        let space = plat.new_address_space().expect("space");
        let pid = plat.stub_pid(space).expect("stub pid");
        map_page(
            plat.as_ref(),
            space,
            code_reg.id,
            code_addr,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");

        let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu");
        let mut regs = X86_64::init_user_regs(code_addr + 8, 0x0000_0000_0060_0000);
        regs.rax = syscall::SYS_GETPID;
        assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));

        let barrier = Arc::new(Barrier::new(2));
        let b2 = Arc::clone(&barrier);
        let p2 = Arc::clone(&plat);
        let destroyer = thread::spawn(move || {
            b2.wait();
            p2.destroy_address_space(space)
                .expect("destroy space vs destroy_vcpu");
        });

        barrier.wait();
        plat.destroy_vcpu(vcpu)
            .expect("destroy_vcpu vs destroy_address_space");
        destroyer.join().expect("join destroyer");
        assert_pid_reaped(pid);
    }

    // Case 3: `destroy_address_space` racing simultaneously with lazy `spawn_vcpu_thread`
    //         on the first `run()` of a freshly created vCPU.
    for _ in 0..ROUNDS {
        let space = plat.new_address_space().expect("space");
        let pid = plat.stub_pid(space).expect("stub pid");
        map_page(
            plat.as_ref(),
            space,
            code_reg.id,
            code_addr,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");

        let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu");
        let barrier = Arc::new(Barrier::new(2));
        let b2 = Arc::clone(&barrier);
        let p2 = Arc::clone(&plat);
        let destroyer = thread::spawn(move || {
            b2.wait();
            p2.destroy_address_space(space)
                .expect("destroy space vs spawn_vcpu_thread");
        });

        let mut regs = X86_64::init_user_regs(code_addr + 8, 0x0000_0000_0060_0000);
        regs.rax = syscall::SYS_GETPID;
        barrier.wait();
        let _ = plat.run(vcpu, space, &mut regs);
        destroyer.join().expect("join destroyer");
        plat.destroy_vcpu(vcpu)
            .expect("destroy_vcpu after spawn race");
        assert_pid_reaped(pid);
    }
}

/// Regression test for the Linux `exit_ptrace()` missed-wakeup deadlock during
/// multi-threaded `exit_group` teardown:
///
/// 1. Multiple worker OS threads each seize a stub vCPU thread in the same
///    `Space`, then race `destroy_vcpu` + immediate OS-thread exit against a
///    sibling worker thread calling `destroy_address_space` while still owning
///    its own live vCPU in that `Space`.
/// 2. An abandoned tracer OS thread exits without calling `destroy_vcpu` while
///    another thread concurrently calls `destroy_address_space`.
///
/// Both cases must complete promptly with zero deadlocks and zero zombie stubs.
#[test]
fn x86_64_ptrace_destroy_space_vs_exiting_tracer_threads_does_not_deadlock() {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat =
        Arc::new(PtracePlatform::with_registry(registry).expect("PtracePlatform::with_registry"));

    let code_reg = host.alloc_backing(PAGE).expect("alloc code");
    // `syscall; jmp $-2`
    write_host_bytes(code_reg.base, 0x00, &[0x0f, 0x05, 0xeb, 0xfc]);
    let code_addr = 0x0000_0000_0040_0000u64;

    // Case 1: 3 worker tracer threads call `destroy_vcpu` and immediately exit
    // their OS threads while a 4th worker thread (which also holds a live vCPU
    // in `space`) concurrently calls `destroy_address_space`.
    const ROUNDS: usize = 32;
    const WORKERS: usize = 4;
    for _ in 0..ROUNDS {
        let space = plat.new_address_space().expect("space");
        let pid = plat.stub_pid(space).expect("stub pid");
        map_page(
            plat.as_ref(),
            space,
            code_reg.id,
            code_addr,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");

        let barrier = Arc::new(Barrier::new(WORKERS));
        let mut handles = Vec::with_capacity(WORKERS);
        for idx in 0..WORKERS {
            let p = Arc::clone(&plat);
            let b = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                let vcpu = p.new_vcpu(&VcpuConfig::default()).expect("vcpu");
                let mut regs = X86_64::init_user_regs(code_addr, 0x0000_0000_0060_0000);
                regs.rax = syscall::SYS_GETPID;
                assert_eq!(p.run(vcpu, space, &mut regs), Ok(Exit::Syscall));

                b.wait();
                if idx == 0 {
                    p.destroy_address_space(space)
                        .expect("destroy_address_space");
                    p.destroy_vcpu(vcpu).expect("destroy_vcpu on destroyer");
                } else {
                    p.destroy_vcpu(vcpu)
                        .expect("destroy_vcpu on exiting worker");
                }
                // OS thread exits immediately here.
            }));
        }
        for h in handles {
            h.join().expect("worker joined cleanly");
        }
        assert_pid_reaped(pid);
    }

    // Case 2: Tracer thread exits WITHOUT calling `destroy_vcpu` (triggering
    // Linux `exit_ptrace()` unlink/auto-reap) concurrently with another worker
    // calling `destroy_address_space` while holding its own live vCPU.
    for _ in 0..16 {
        let space = plat.new_address_space().expect("space");
        let pid = plat.stub_pid(space).expect("stub pid");
        map_page(
            plat.as_ref(),
            space,
            code_reg.id,
            code_addr,
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");

        let barrier = Arc::new(Barrier::new(2));
        let p_abandoned = Arc::clone(&plat);
        let b_abandoned = Arc::clone(&barrier);
        let abandoned = thread::spawn(move || {
            let vcpu = p_abandoned.new_vcpu(&VcpuConfig::default()).expect("vcpu");
            let mut regs = X86_64::init_user_regs(code_addr, 0x0000_0000_0060_0000);
            regs.rax = syscall::SYS_GETPID;
            assert_eq!(p_abandoned.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
            b_abandoned.wait();
            // Intentionally exit OS thread without calling `destroy_vcpu`.
        });

        let p_destroyer = Arc::clone(&plat);
        let b_destroyer = Arc::clone(&barrier);
        let destroyer = thread::spawn(move || {
            let vcpu = p_destroyer.new_vcpu(&VcpuConfig::default()).expect("vcpu");
            let mut regs = X86_64::init_user_regs(code_addr, 0x0000_0000_0060_0000);
            regs.rax = syscall::SYS_GETPID;
            assert_eq!(p_destroyer.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
            b_destroyer.wait();
            p_destroyer
                .destroy_address_space(space)
                .expect("destroy_address_space vs abandoned tracer");
            p_destroyer
                .destroy_vcpu(vcpu)
                .expect("destroy_vcpu after abandoned tracer");
        });

        abandoned.join().expect("abandoned tracer joined");
        destroyer.join().expect("destroyer joined");
        assert_pid_reaped(pid);
    }

    host.release_region(code_reg.id).expect("release code");
}

#[test]
fn x86_64_ptrace_reset_vcpu_returns_unsupported_and_leaves_vcpu_unchanged() {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat = PtracePlatform::with_registry(registry).expect("PtracePlatform::with_registry");
    let p: &dyn Platform = &plat;

    let space = p.new_address_space().expect("new_address_space");
    let code_reg = host.alloc_backing(PAGE).expect("alloc code");
    // `mov eax, 39 (SYS_getpid); syscall`
    write_host_bytes(
        code_reg.base,
        0,
        &[0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05],
    );
    let code_va = 0x0000_0000_0040_0000u64;
    map_page(p, space, code_reg.id, code_va, Prot::READ.union(Prot::EXEC)).expect("map code");

    let vcpu = p.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

    // Default trait impl returns Unsupported before first run without altering the vCPU.
    assert_eq!(p.reset_vcpu(vcpu), Err(PlatformError::Unsupported));

    let mut fp_in = FpState::default();
    fp_in.xmm_space[0] = [0x1122_3344_5566_7788, 0x99aa_bbcc_ddee_ff00];
    p.set_fp_state(vcpu, &fx_image(p, &fp_in))
        .expect("set_fp_state");

    let mut regs = X86_64::init_user_regs(code_va, 0x0000_0000_0060_0000);
    assert_eq!(p.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(regs.orig_rax, syscall::SYS_GETPID);

    // Latched kick and FP state must remain intact after Unsupported reset_vcpu.
    p.kick(vcpu).expect("kick");
    assert_eq!(p.reset_vcpu(vcpu), Err(PlatformError::Unsupported));

    let mut fp_out = [0u8; FP_BUF];
    p.get_fp_state(vcpu, &mut fp_out).expect("get_fp_state");
    let fixed: &[u8; FpState::FXSAVE_SIZE] = fp_out[..FpState::FXSAVE_SIZE].try_into().unwrap();
    assert_eq!(
        FpState::from_le_bytes(fixed).xmm_space[0],
        fp_in.xmm_space[0]
    );

    let mut regs2 = X86_64::init_user_regs(code_va, 0x0000_0000_0060_0000);
    assert_eq!(p.run(vcpu, space, &mut regs2), Ok(Exit::Kicked));
    assert_eq!(p.run(vcpu, space, &mut regs2), Ok(Exit::Syscall));

    p.destroy_vcpu(vcpu).expect("destroy_vcpu");
    p.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(code_reg.id).expect("release code");
}
