//! Acceptance tests for Package R3 (`rvisor-kernel-platform`: Linux `Host` and
//! arm64 `ptrace` `Platform` backend).
//!
//! Run on Linux via `cargo xtask linux-test rvisor-kernel-platform acceptance_r3`.

#[cfg(target_os = "linux")]
mod temp_dir {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    pub struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        pub fn new(prefix: &str) -> Self {
            let pid = std::process::id();
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("rvisor-{prefix}-{pid}-{seq}"));
            fs::create_dir_all(&path).expect("create unique temp dir");
            Self { path }
        }

        pub fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
mod arm64_helpers {
    use rvisor_kernel_core::{
        ExtentRun, GuestRange, Host, HostRegion, MapSource, Platform, Prot, SpaceId,
    };
    use rvisor_kernel_platform::{LinuxHost, PtracePlatform};

    // Verified AArch64 instruction encodings (little-endian).
    pub const INSN_SVC0: u32 = 0xD400_0001;
    pub const INSN_NOP: u32 = 0xD503_201F;
    pub const INSN_BRK0: u32 = 0xD420_0000;
    pub const INSN_UDF0: u32 = 0x0000_0000;
    pub const INSN_B_SELF: u32 = 0x1400_0000;
    pub const INSN_LDR_X1_X0: u32 = 0xF940_0001;
    pub const INSN_STR_X1_X0: u32 = 0xF900_0001;
    pub const INSN_MRS_X9_TPIDR_EL0: u32 = 0xD53B_D049;
    pub const INSN_ADD_V0_V0_V1_2D: u32 = 0x4EE1_8400;
    pub const INSN_ADD_V2_V0_V1_2D: u32 = 0x4EE1_8402;

    pub fn write_insns(region: &HostRegion, insns: &[u32]) {
        assert!(core::mem::size_of_val(insns) <= region.len);
        let dst = region.base as *mut u32;
        for (i, &word) in insns.iter().enumerate() {
            // SAFETY: `region.base` points to `region.len` writable bytes mapped RW in the warden.
            unsafe {
                dst.add(i).write_volatile(word);
            }
        }
    }

    pub fn map_code_page(
        host: &LinuxHost,
        platform: &PtracePlatform,
        space: SpaceId,
        guest_addr: u64,
        insns: &[u32],
    ) -> HostRegion {
        let region = host.alloc_backing(4096).expect("alloc code page");
        write_insns(&region, insns);
        platform
            .map(
                space,
                GuestRange::new(guest_addr, 4096),
                MapSource::Extents(ExtentRun {
                    region: region.id,
                    offset: 0,
                    len: 4096,
                }),
                Prot::READ.union(Prot::EXEC),
            )
            .expect("map code page");
        region
    }
}

#[cfg(target_os = "linux")]
#[test]
fn r3_linux_host_alloc_private_map_and_pagemap_dirty_pages() {
    use std::fs;
    use std::thread;
    use std::time::Duration;

    use rvisor_kernel_core::{Host, HostError};
    use rvisor_kernel_platform::LinuxHost;

    let host = LinuxHost::new();
    let page_size = host.page_size();
    assert!(page_size >= 4096 && page_size.is_power_of_two());

    // 1. Allocate zero-initialized private anonymous region (`MAP_PRIVATE | MAP_ANONYMOUS`)
    //    and shareable backing region (`memfd_create` + `MAP_SHARED`), verifying `discard_pages`.
    let anon = host.alloc_region(4096 * 2).expect("alloc_region");
    assert!(anon.len >= 4096 * 2);
    assert_eq!(anon.base % page_size, 0);
    for i in 0..8192 {
        // SAFETY: `anon.base` is mapped RW for `anon.len` bytes.
        let b = unsafe { *((anon.base as *const u8).add(i)) };
        assert_eq!(b, 0, "anonymous region byte {i} must start zeroed");
    }
    unsafe {
        *(anon.base as *mut u64) = 0xDEAD_BEEF_CAFE_BABE;
        assert_eq!(*(anon.base as *const u64), 0xDEAD_BEEF_CAFE_BABE);
    }
    host.discard_pages(anon.id, 0, page_size / 4096)
        .expect("discard_pages on private anon");
    assert_eq!(
        unsafe { *(anon.base as *const u64) },
        0,
        "discarded private anon page must zero-refault"
    );

    let backing = host.alloc_backing(page_size * 2).expect("alloc_backing");
    assert!(backing.len >= page_size * 2);
    assert_eq!(backing.base % page_size, 0);
    unsafe {
        *(backing.base as *mut u64) = 0x1122_3344_5566_7788;
        assert_eq!(*(backing.base as *const u64), 0x1122_3344_5566_7788);
    }
    host.discard_pages(backing.id, 0, page_size / 4096)
        .expect("discard_pages on memfd backing");
    assert_eq!(
        unsafe { *(backing.base as *const u64) },
        0,
        "discarded memfd backing page must zero-refault"
    );

    // 2. Create a 4-page read-only file in a fresh temp dir and map it privately (CoW).
    let tmp = temp_dir::TempDir::new("r3-pagemap");
    let file_path = tmp.path().join("readonly.bin");
    let mut initial = vec![0u8; page_size * 4];
    for p in 0..4 {
        let fill = (0xA0 + p) as u8;
        initial[p * page_size..(p + 1) * page_size].fill(fill);
    }
    fs::write(&file_path, &initial).expect("write temp file");

    let source_id = host
        .register_readonly_path(&file_path)
        .expect("register_readonly_path");
    let priv_region = host
        .map_readonly_private(source_id, 0, page_size * 4)
        .expect("map_readonly_private");

    // Page 0: untouched.
    // Page 1: read-only touched (faults in file-backed page, MUST stay clean!).
    // Page 2: written (CoW break -> anonymous page, MUST be reported dirty!).
    // Page 3: untouched.
    let read_val = unsafe { *((priv_region.base as *const u8).add(page_size)) };
    assert_eq!(read_val, 0xA1);
    unsafe {
        *((priv_region.base as *mut u8).add(page_size * 2)) = 0x55;
    }

    let pages_per_host_page = page_size / 4096;
    let total_4k_pages = priv_region.len / 4096;
    let mut bitmap = vec![u64::MAX; total_4k_pages.div_ceil(64)];
    let dirty_count = host
        .dirty_pages(priv_region.id, 0, total_4k_pages, &mut bitmap)
        .expect("dirty_pages");

    assert_eq!(
        dirty_count, pages_per_host_page,
        "only the written host page must be reported dirty"
    );
    for p in 0..total_4k_pages {
        let bit = (bitmap[p / 64] >> (p % 64)) & 1;
        let expected = usize::from(p / pages_per_host_page == 2);
        assert_eq!(
            bit as usize, expected,
            "unexpected dirty bit for 4 KiB page {p}"
        );
    }

    // Confirm underlying read-only file was NOT modified by the private write.
    let on_disk = fs::read(&file_path).expect("re-read temp file");
    assert_eq!(on_disk[page_size * 2], 0xA2);

    // Confirm discard_pages on PrivateFile returns Unsupported (even for page_count == 0).
    assert_eq!(
        host.discard_pages(priv_region.id, 0, 0),
        Err(HostError::Unsupported)
    );

    // 3. Monotonic, boottime, realtime clocks advance and fill_random produces entropy.
    let mut rnd = [0u8; 32];
    host.fill_random(&mut rnd).expect("fill_random");
    assert!(rnd.iter().any(|&b| b != 0), "fill_random must fill entropy");

    let m1 = host.monotonic_nanos();
    let b1 = host.boottime_nanos();
    let r1 = host.realtime_nanos();
    assert!(
        r1 > 1_500_000_000_000_000_000,
        "realtime clock should be after 2017"
    );
    thread::sleep(Duration::from_millis(2));
    let m2 = host.monotonic_nanos();
    let b2 = host.boottime_nanos();
    let r2 = host.realtime_nanos();
    assert!(m2 > m1, "monotonic clock must advance ({m1} -> {m2})");
    assert!(b2 > b1, "boottime clock must advance ({b1} -> {b2})");
    assert!(r2 >= r1, "realtime clock must advance ({r1} -> {r2})");

    // 4. Release regions cleanly and verify double-release returns NotFound.
    host.release_region(priv_region.id)
        .expect("release private region");
    assert_eq!(
        host.release_region(priv_region.id),
        Err(HostError::NotFound)
    );
    host.release_region(backing.id)
        .expect("release backing region");
    assert_eq!(host.release_region(backing.id), Err(HostError::NotFound));
    host.release_region(anon.id).expect("release anon region");
    assert_eq!(host.release_region(anon.id), Err(HostError::NotFound));
    host.unregister_source(source_id)
        .expect("unregister_source");
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
#[test]
fn r3_ptrace_runs_arm64_guest_traps_syscall_and_preserves_tpidr_el0() {
    use rvisor_kernel_arch::Regs;
    use rvisor_kernel_core::{Exit, Host, Platform, VcpuConfig, VcpuId};
    use rvisor_kernel_platform::{LinuxHost, PtracePlatform};

    let host = LinuxHost::new();
    let platform = PtracePlatform::new().expect("PtracePlatform::new");
    let space = platform.new_address_space().expect("new_address_space");
    let vcpu = platform
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu");

    let code_addr = 0x0000_0000_0040_0000u64;
    // Read hardware TPIDR_EL0 into x9 inside guest code, then issue `svc #0`.
    let code_region = arm64_helpers::map_code_page(
        &host,
        &platform,
        space,
        code_addr,
        &[
            arm64_helpers::INSN_MRS_X9_TPIDR_EL0,
            arm64_helpers::INSN_SVC0,
        ],
    );

    let tls_val = 0x0000_1234_5678_9AB0u64;
    let mut regs = Regs::default();
    regs.pt.pc = code_addr;
    regs.pt.sp = 0x0000_0000_0050_0000;
    regs.pt.x[8] = rvisor_kernel_arch::arm64::syscall::SYS_WRITE;
    regs.pt.x[0] = 1;
    regs.pt.x[1] = 0x1111_2222_3333_4444;
    regs.pt.x[2] = 13;
    regs.pt.x[3] = 0x3333;
    regs.pt.x[4] = 0x4444;
    regs.pt.x[5] = 0x5555;
    regs.pt.x[7] = 0x7777_8888_9999_AAAA;
    regs.tpidr_el0 = tls_val;

    let exit = platform.run(vcpu, space, &mut regs).expect("Platform::run");
    assert_eq!(exit, Exit::Syscall);
    assert_eq!(regs.pt.pc, code_addr + 8);
    assert_eq!(regs.pt.x[8], rvisor_kernel_arch::arm64::syscall::SYS_WRITE);
    assert_eq!(regs.pt.x[0], 1);
    assert_eq!(regs.pt.x[1], 0x1111_2222_3333_4444);
    assert_eq!(regs.pt.x[2], 13);
    assert_eq!(regs.pt.x[3], 0x3333);
    assert_eq!(regs.pt.x[4], 0x4444);
    assert_eq!(regs.pt.x[5], 0x5555);
    assert_eq!(regs.pt.x[7], 0x7777_8888_9999_AAAA);
    // Guest `mrs x9, tpidr_el0` observed the exact TLS value loaded via NT_ARM_TLS.
    assert_eq!(regs.pt.x[9], tls_val);
    assert_eq!(regs.tpidr_el0, tls_val);

    platform.destroy_vcpu(vcpu).expect("destroy_vcpu");
    platform
        .destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(code_region.id).expect("release code");
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
#[test]
fn r3_ptrace_preserves_fp_state_across_guest_run() {
    use rvisor_kernel_arch::Regs;
    use rvisor_kernel_arch::arm64::FpState;
    use rvisor_kernel_core::{Exit, Host, Platform, VcpuConfig, VcpuId};
    use rvisor_kernel_platform::{LinuxHost, PtracePlatform};

    let host = LinuxHost::new();
    let platform = PtracePlatform::new().expect("PtracePlatform::new");
    let space = platform.new_address_space().expect("new_address_space");
    let vcpu = platform
        .new_vcpu(&VcpuConfig {
            id: VcpuId(2),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu");

    let code_addr = 0x0000_0000_0041_0000u64;
    // Execute `add v2.2d, v0.2d, v1.2d` then `svc #0`: proves v0/v1 were loaded
    // into hardware NEON registers, v2 was computed and read back, and v3..v31
    // plus fpsr/fpcr were faithfully preserved via NT_PRFPREG + get/set_fp_state.
    let code_region = arm64_helpers::map_code_page(
        &host,
        &platform,
        space,
        code_addr,
        &[
            arm64_helpers::INSN_ADD_V2_V0_V1_2D,
            arm64_helpers::INSN_SVC0,
        ],
    );

    let mut regs = Regs::default();
    regs.pt.pc = code_addr;
    regs.pt.x[8] = rvisor_kernel_arch::arm64::syscall::SYS_GETPID;

    let mut initial_fp = FpState::default();
    for (i, slot) in initial_fp.vregs.iter_mut().enumerate() {
        *slot = [
            0x0100_0000_0000_0001u64.wrapping_mul((i + 1) as u64),
            0x0200_0000_0000_0003u64.wrapping_mul((i + 1) as u64),
        ];
    }
    initial_fp.vregs[0] = [10, 20];
    initial_fp.vregs[1] = [30, 40];
    // Valid architectural FPSR (QC/IDC/IXC sticky flags) and FPCR (FZ=1, RMode=RZ).
    initial_fp.fpsr = 0x0800_0010;
    initial_fp.fpcr = 0x01C0_0000;

    platform
        .set_fp_state(vcpu, &initial_fp.to_le_bytes())
        .expect("set_fp_state");

    let exit = platform.run(vcpu, space, &mut regs).expect("Platform::run");
    assert_eq!(exit, Exit::Syscall);

    let mut out_bytes = [0u8; FpState::SIZE];
    platform
        .get_fp_state(vcpu, &mut out_bytes)
        .expect("get_fp_state");
    let final_fp = FpState::from_le_bytes(&out_bytes);

    assert_eq!(final_fp.vregs[0], [10, 20]);
    assert_eq!(final_fp.vregs[1], [30, 40]);
    assert_eq!(
        final_fp.vregs[2],
        [40, 60],
        "hardware NEON add v2.2d, v0.2d, v1.2d result"
    );
    for i in 3..32 {
        assert_eq!(
            final_fp.vregs[i], initial_fp.vregs[i],
            "NEON register v{i} must be preserved"
        );
    }
    assert_eq!(final_fp.fpsr, initial_fp.fpsr);
    assert_eq!(final_fp.fpcr, initial_fp.fpcr);
    assert_eq!(final_fp._reserved, [0, 0]);

    platform.destroy_vcpu(vcpu).expect("destroy_vcpu");
    platform
        .destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(code_region.id).expect("release code");
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
#[test]
fn r3_ptrace_surfaces_fault_address_and_signal_info() {
    use std::thread;
    use std::time::Duration;

    use rvisor_kernel_abi::signal::{BUS_ADRALN, SI_USER, SIGBUS, SIGILL, SIGSEGV, SIGTRAP};
    use rvisor_kernel_arch::Regs;
    use rvisor_kernel_core::{Access, Exit, Host, Platform, VcpuConfig, VcpuId};
    use rvisor_kernel_platform::{LinuxHost, PtracePlatform};

    let host = LinuxHost::new();
    let platform = PtracePlatform::new().expect("PtracePlatform::new");
    let space = platform.new_address_space().expect("new_address_space");
    let stub_pid = platform.stub_pid(space).expect("stub_pid");
    let vcpu = platform
        .new_vcpu(&VcpuConfig {
            id: VcpuId(3),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu");

    let code_addr = 0x0000_0000_0042_0000u64;
    // Offset 0:  `ldr x1, [x0]` (data fault on unmapped address)
    // Offset 4:  `brk #0`       (synchronous SIGTRAP)
    // Offset 8:  `udf #0`       (synchronous SIGILL)
    // Offset 12: `b .`          (spin loop for synthetic SI_USER SIGSEGV test)
    let code_region = arm64_helpers::map_code_page(
        &host,
        &platform,
        space,
        code_addr,
        &[
            arm64_helpers::INSN_LDR_X1_X0,
            arm64_helpers::INSN_BRK0,
            arm64_helpers::INSN_UDF0,
            arm64_helpers::INSN_B_SELF,
        ],
    );

    // 1. Unmapped memory dereference -> Exit::Fault with exact faulting address.
    let fault_target = 0x0000_0000_1234_5678u64;
    let mut regs = Regs::default();
    regs.pt.pc = code_addr;
    regs.pt.x[0] = fault_target;

    let exit = platform.run(vcpu, space, &mut regs).expect("fault run");
    assert_eq!(
        exit,
        Exit::Fault {
            addr: fault_target,
            access: Access::UNKNOWN,
        }
    );
    assert_eq!(regs.pt.pc, code_addr);

    // 2. Synchronous `brk #0` trap -> Exit::Signal(SIGTRAP) with non-zero kernel si_code and exact pc addr.
    regs.pt.pc = code_addr + 4;
    let exit = platform.run(vcpu, space, &mut regs).expect("brk run");
    match exit {
        Exit::Signal(info) => {
            assert_eq!(info.signo, SIGTRAP);
            assert!(
                info.code > 0,
                "expected kernel-generated TRAP_* code, got {}",
                info.code
            );
            assert_eq!(info.addr, code_addr + 4);
        }
        other => panic!("expected Exit::Signal(SIGTRAP), got {other:?}"),
    }

    // 3. Synchronous `udf #0` trap -> Exit::Signal(SIGILL) with exact faulting instruction pc.
    regs.pt.pc = code_addr + 8;
    let exit = platform.run(vcpu, space, &mut regs).expect("udf run");
    match exit {
        Exit::Signal(info) => {
            assert_eq!(info.signo, SIGILL);
            assert!(
                info.code > 0,
                "expected kernel-generated ILL_* code, got {}",
                info.code
            );
            assert_eq!(info.addr, code_addr + 8);
        }
        other => panic!("expected Exit::Signal(SIGILL), got {other:?}"),
    }

    // 4. Unaligned instruction fetch (PC alignment fault) -> Exit::Signal(SIGBUS, BUS_ADRALN).
    regs.pt.pc = code_addr + 2;
    let exit = platform
        .run(vcpu, space, &mut regs)
        .expect("unaligned pc run");
    match exit {
        Exit::Signal(info) => {
            assert_eq!(info.signo, SIGBUS);
            assert_eq!(info.code, BUS_ADRALN);
            assert_eq!(info.addr, code_addr + 2);
        }
        other => panic!("expected Exit::Signal(SIGBUS), got {other:?}"),
    }

    // 5. Non-page-fault SIGSEGV (`SI_USER` via `kill(stub_pid, SIGSEGV)`) -> Exit::Signal(SIGSEGV).
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    regs.pt.pc = code_addr + 12;
    let exit = thread::scope(|s| {
        let runner = s.spawn(|| platform.run(vcpu, space, &mut regs));
        thread::sleep(Duration::from_millis(10));
        let rc = unsafe { kill(stub_pid, SIGSEGV) };
        assert_eq!(rc, 0, "kill(stub_pid, SIGSEGV) failed");
        runner
            .join()
            .expect("runner thread joined")
            .expect("synthetic SIGSEGV run")
    });
    match exit {
        Exit::Signal(info) => {
            assert_eq!(info.signo, SIGSEGV);
            assert_eq!(info.code, SI_USER);
        }
        other => panic!("expected Exit::Signal(SIGSEGV, SI_USER), got {other:?}"),
    }

    platform.destroy_vcpu(vcpu).expect("destroy_vcpu");
    platform
        .destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(code_region.id).expect("release code");
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
#[test]
fn r3_ptrace_protect_unmap_kick_and_clean_reap() {
    use std::path::Path;
    use std::thread;
    use std::time::{Duration, Instant};

    use rvisor_kernel_arch::Regs;
    use rvisor_kernel_core::{
        Access, Exit, ExtentRun, GuestRange, Host, MapSource, Platform, Prot, VcpuConfig, VcpuId,
    };
    use rvisor_kernel_platform::{LinuxHost, PtracePlatform};

    let host = LinuxHost::new();
    let platform = PtracePlatform::new().expect("PtracePlatform::new");
    let space = platform.new_address_space().expect("new_address_space");
    let stub_pid = platform.stub_pid(space).expect("stub_pid");
    assert!(Path::new(&format!("/proc/{stub_pid}")).exists());

    let vcpu = platform
        .new_vcpu(&VcpuConfig {
            id: VcpuId(4),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu");

    let code_addr = 0x0000_0000_0043_0000u64;
    let data_addr = 0x0000_0000_0044_0000u64;

    // Offset 0: `str x1, [x0]; svc #0` (write to data page then trap)
    // Offset 8: `ldr x1, [x0]; svc #0` (read from data page then trap)
    // Offset 16: `b .`                 (infinite spin loop for kick test)
    let code_region = arm64_helpers::map_code_page(
        &host,
        &platform,
        space,
        code_addr,
        &[
            arm64_helpers::INSN_STR_X1_X0,
            arm64_helpers::INSN_SVC0,
            arm64_helpers::INSN_LDR_X1_X0,
            arm64_helpers::INSN_SVC0,
            arm64_helpers::INSN_B_SELF,
            arm64_helpers::INSN_NOP,
        ],
    );

    let data_region = host.alloc_backing(4096).expect("alloc data page");
    platform
        .map(
            space,
            GuestRange::new(data_addr, 4096),
            MapSource::Extents(ExtentRun {
                region: data_region.id,
                offset: 0,
                len: 4096,
            }),
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map RW data page");

    // (1a) RW write succeeds and is immediately visible in warden memory.
    let mut regs = Regs::default();
    regs.pt.pc = code_addr;
    regs.pt.x[0] = data_addr + 0x10;
    regs.pt.x[1] = 0xCAFE_F00D_1234_5678;
    assert_eq!(platform.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    let observed = unsafe { *((data_region.base + 0x10) as *const u64) };
    assert_eq!(observed, 0xCAFE_F00D_1234_5678);

    // (1b) Protect to READ-only: write must fault, read must still succeed.
    platform
        .protect(space, GuestRange::new(data_addr, 4096), Prot::READ)
        .expect("protect READ");

    regs.pt.pc = code_addr;
    regs.pt.x[0] = data_addr + 0x10;
    regs.pt.x[1] = 0x1111_2222_3333_4444;
    assert_eq!(
        platform.run(vcpu, space, &mut regs),
        Ok(Exit::Fault {
            addr: data_addr + 0x10,
            access: Access::UNKNOWN,
        })
    );

    regs.pt.pc = code_addr + 8;
    regs.pt.x[0] = data_addr + 0x10;
    regs.pt.x[1] = 0;
    assert_eq!(platform.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(regs.pt.x[1], 0xCAFE_F00D_1234_5678);

    // (1c) Unmap data page: even a read must now fault.
    platform
        .unmap(space, GuestRange::new(data_addr, 4096))
        .expect("unmap data page");

    regs.pt.pc = code_addr + 8;
    regs.pt.x[0] = data_addr + 0x10;
    assert_eq!(
        platform.run(vcpu, space, &mut regs),
        Ok(Exit::Fault {
            addr: data_addr + 0x10,
            access: Access::UNKNOWN,
        })
    );

    // (2) Run infinite loop on thread A and kick from thread B.
    let mut spin_regs = Regs::default();
    spin_regs.pt.pc = code_addr + 16;

    let kick_elapsed = thread::scope(|s| {
        let runner = s.spawn(|| platform.run(vcpu, space, &mut spin_regs));
        thread::sleep(Duration::from_millis(10));
        let start = Instant::now();
        platform.kick(vcpu).expect("Platform::kick");
        let exit = runner
            .join()
            .expect("runner thread joined")
            .expect("run returned");
        assert_eq!(exit, Exit::Kicked);
        start.elapsed()
    });
    assert!(
        kick_elapsed < Duration::from_secs(1),
        "kick should wake guest promptly (took {kick_elapsed:?})"
    );

    // (3) Destroy vCPU and address space; verify stub process is reaped with zero zombies.
    platform.destroy_vcpu(vcpu).expect("destroy_vcpu");
    platform
        .destroy_address_space(space)
        .expect("destroy_address_space");
    assert!(
        !Path::new(&format!("/proc/{stub_pid}")).exists(),
        "stub process /proc/{stub_pid} must be completely reaped after destroy"
    );

    host.release_region(data_region.id).expect("release data");
    host.release_region(code_region.id).expect("release code");
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
#[test]
fn r3_ptrace_enforces_rule_h2_address_space_layout() {
    use rvisor_kernel_arch::ArchKind;
    use rvisor_kernel_arch::arm64::ARM64_LAYOUT;
    use rvisor_kernel_core::{
        ExtentRun, GuestRange, Host, MapSource, Platform, PlatformError, Prot,
    };
    use rvisor_kernel_platform::{LinuxHost, PtracePlatform};

    let host = LinuxHost::new();
    let platform = PtracePlatform::new().expect("PtracePlatform::new");
    let space = platform.new_address_space().expect("new_address_space");

    assert_eq!(platform.layout(), ARM64_LAYOUT);
    assert_eq!(platform.caps().arch, ArchKind::Arm64);
    assert!(!platform.caps().cpu_feature_masking);
    assert!(!platform.caps().native_dirty_tracking);
    assert!(!platform.caps().precise_fault_access);
    assert!(platform.caps().device_mapping);
    assert!(platform.caps().vcpu_thread_movable);
    assert!(
        ARM64_LAYOUT
            .stub_reserved
            .contains(platform.stub_page_addr())
    );

    // Private anonymous regions from `alloc_region` MUST be rejected by `Platform::map`.
    let priv_anon = host.alloc_region(4096).expect("alloc_region");
    assert_eq!(
        platform.map(
            space,
            GuestRange::new(0x0000_0000_0045_0000, 4096),
            MapSource::Extents(ExtentRun {
                region: priv_anon.id,
                offset: 0,
                len: 4096,
            }),
            Prot::READ,
        ),
        Err(PlatformError::InvalidArgument)
    );
    host.release_region(priv_anon.id)
        .expect("release priv_anon");

    let region = host.alloc_backing(4096 * 2).expect("alloc backing");
    let one_page = MapSource::Extents(ExtentRun {
        region: region.id,
        offset: 0,
        len: 4096,
    });
    let two_pages = MapSource::Extents(ExtentRun {
        region: region.id,
        offset: 0,
        len: 8192,
    });

    // Reject low_reserved (exact & straddling).
    assert_eq!(
        platform.map(space, GuestRange::new(0, 4096), one_page, Prot::READ),
        Err(PlatformError::InvalidAddress)
    );
    assert_eq!(
        platform.map(
            space,
            GuestRange::new(ARM64_LAYOUT.low_reserved.end - 4096, 8192),
            two_pages,
            Prot::READ,
        ),
        Err(PlatformError::InvalidAddress)
    );

    // Reject stub_reserved.
    assert_eq!(
        platform.map(
            space,
            GuestRange::new(ARM64_LAYOUT.stub_reserved.start, 4096),
            one_page,
            Prot::READ,
        ),
        Err(PlatformError::InvalidAddress)
    );
    assert_eq!(
        platform.protect(
            space,
            GuestRange::new(ARM64_LAYOUT.stub_reserved.start, 4096),
            Prot::READ,
        ),
        Err(PlatformError::InvalidAddress)
    );
    assert_eq!(
        platform.unmap(
            space,
            GuestRange::new(ARM64_LAYOUT.stub_reserved.start, 4096),
        ),
        Err(PlatformError::InvalidAddress)
    );

    // Reject non-trampoline pages inside vdso_reserved.
    assert_eq!(
        platform.map(
            space,
            GuestRange::new(ARM64_LAYOUT.sigreturn_trampoline_page + 4096, 4096),
            one_page,
            Prot::READ,
        ),
        Err(PlatformError::InvalidAddress)
    );

    // Permit sigreturn_trampoline_page (map, protect, unmap).
    let tramp = GuestRange::new(ARM64_LAYOUT.sigreturn_trampoline_page, 4096);
    platform
        .map(space, tramp, one_page, Prot::READ.union(Prot::EXEC))
        .expect("sigreturn_trampoline_page must be mappable");
    platform
        .protect(space, tramp, Prot::READ)
        .expect("sigreturn_trampoline_page must be protectable");
    platform
        .unmap(space, tramp)
        .expect("sigreturn_trampoline_page must be unmappable");

    platform
        .destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(region.id).expect("release region");
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
#[test]
fn r3_ptrace_reset_vcpu_unknown_never_ran_and_basic_reuse() {
    use rvisor_kernel_arch::Regs;
    use rvisor_kernel_core::{Exit, Host, Platform, PlatformError, SpaceId, VcpuConfig, VcpuId};
    use rvisor_kernel_platform::{LinuxHost, PtracePlatform};

    let host = LinuxHost::new();
    let platform = PtracePlatform::new().expect("PtracePlatform::new");

    // Unknown id returns InvalidArgument.
    assert_eq!(
        platform.reset_vcpu(VcpuId(999_999)),
        Err(PlatformError::InvalidArgument)
    );

    let space_a = platform.new_address_space().expect("space A");
    let space_b = platform.new_address_space().expect("space B");
    let vcpu = platform
        .new_vcpu(&VcpuConfig {
            id: VcpuId(101),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu");

    // Resetting a vCPU that never ran succeeds and leaves it runnable.
    platform.reset_vcpu(vcpu).expect("reset before first run");

    let code_addr = 0x0000_0000_0040_0000u64;
    let code_a = arm64_helpers::map_code_page(
        &host,
        &platform,
        space_a,
        code_addr,
        &[
            arm64_helpers::INSN_MRS_X9_TPIDR_EL0,
            arm64_helpers::INSN_SVC0,
        ],
    );
    let code_b = arm64_helpers::map_code_page(
        &host,
        &platform,
        space_b,
        code_addr,
        &[
            arm64_helpers::INSN_MRS_X9_TPIDR_EL0,
            arm64_helpers::INSN_SVC0,
        ],
    );

    let run_basic = |space: SpaceId, seed: u64| {
        let tls_val = 0x0000_1234_5678_0000 | (seed << 4);
        let mut regs = Regs::default();
        regs.pt.pc = code_addr;
        regs.pt.sp = 0x0000_0000_0050_0000;
        regs.pt.x[8] = rvisor_kernel_arch::arm64::syscall::SYS_WRITE;
        regs.pt.x[0] = 1 + seed;
        regs.pt.x[1] = 0x1111_2222_3333_0000 | seed;
        regs.pt.x[2] = 13 + seed;
        regs.pt.x[3] = 0x3333 ^ seed;
        regs.pt.x[4] = 0x4444 ^ seed;
        regs.pt.x[5] = 0x5555 ^ seed;
        regs.pt.x[7] = 0x7777_8888_9999_0000 | seed;
        regs.tpidr_el0 = tls_val;

        let exit = platform.run(vcpu, space, &mut regs).expect("Platform::run");
        assert_eq!(exit, Exit::Syscall);
        assert_eq!(regs.pt.pc, code_addr + 8);
        assert_eq!(regs.pt.x[8], rvisor_kernel_arch::arm64::syscall::SYS_WRITE);
        assert_eq!(regs.pt.x[0], 1 + seed);
        assert_eq!(regs.pt.x[1], 0x1111_2222_3333_0000 | seed);
        assert_eq!(regs.pt.x[2], 13 + seed);
        assert_eq!(regs.pt.x[3], 0x3333 ^ seed);
        assert_eq!(regs.pt.x[4], 0x4444 ^ seed);
        assert_eq!(regs.pt.x[5], 0x5555 ^ seed);
        assert_eq!(regs.pt.x[7], 0x7777_8888_9999_0000 | seed);
        assert_eq!(regs.pt.x[9], tls_val);
        assert_eq!(regs.tpidr_el0, tls_val);
    };

    // Run in A, reset, then run in B and again in A.
    run_basic(space_a, 1);
    platform.reset_vcpu(vcpu).expect("reset after run in A");
    run_basic(space_b, 2);
    run_basic(space_a, 3);

    platform.destroy_vcpu(vcpu).expect("destroy_vcpu");
    platform
        .destroy_address_space(space_b)
        .expect("destroy space B");
    platform
        .destroy_address_space(space_a)
        .expect("destroy space A");
    host.release_region(code_b.id).expect("release code B");
    host.release_region(code_a.id).expect("release code A");
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
#[test]
fn r3_ptrace_reset_vcpu_clears_latched_kick() {
    use rvisor_kernel_arch::Regs;
    use rvisor_kernel_core::{Exit, Host, Platform, VcpuConfig, VcpuId};
    use rvisor_kernel_platform::{LinuxHost, PtracePlatform};

    let host = LinuxHost::new();
    let platform = PtracePlatform::new().expect("PtracePlatform::new");
    let space = platform.new_address_space().expect("new_address_space");
    let vcpu = platform
        .new_vcpu(&VcpuConfig {
            id: VcpuId(102),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu");

    let code_addr = 0x0000_0000_0040_0000u64;
    let code_region = arm64_helpers::map_code_page(
        &host,
        &platform,
        space,
        code_addr,
        &[arm64_helpers::INSN_NOP, arm64_helpers::INSN_SVC0],
    );

    let mut regs = Regs::default();
    regs.pt.pc = code_addr;
    regs.pt.x[8] = rvisor_kernel_arch::arm64::syscall::SYS_GETPID;

    // Control: without reset_vcpu, a pre-latched kick causes the next run to return Exit::Kicked.
    platform.kick(vcpu).expect("control pre-kick");
    assert_eq!(platform.run(vcpu, space, &mut regs), Ok(Exit::Kicked));
    assert_eq!(regs.pt.pc, code_addr);

    // Pre-latched kick before running is cleared by reset_vcpu.
    platform.kick(vcpu).expect("pre-kick 1");
    platform.reset_vcpu(vcpu).expect("reset clears kick 1");
    assert_eq!(platform.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(regs.pt.pc, code_addr + 8);
    assert_eq!(regs.pt.x[8], rvisor_kernel_arch::arm64::syscall::SYS_GETPID);

    // Pre-latched kick after running in space is also cleared by reset_vcpu.
    regs.pt.pc = code_addr;
    platform.kick(vcpu).expect("pre-kick 2");
    platform.reset_vcpu(vcpu).expect("reset clears kick 2");
    assert_eq!(platform.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(regs.pt.pc, code_addr + 8);

    platform.destroy_vcpu(vcpu).expect("destroy_vcpu");
    platform
        .destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(code_region.id).expect("release code");
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
#[test]
fn r3_ptrace_reset_vcpu_fp_isolation_and_destroyed_space() {
    use rvisor_kernel_arch::Regs;
    use rvisor_kernel_arch::arm64::FpState;
    use rvisor_kernel_core::{Exit, Host, Platform, VcpuConfig, VcpuId};
    use rvisor_kernel_platform::{LinuxHost, PtracePlatform};

    let host = LinuxHost::new();
    let platform = PtracePlatform::new().expect("PtracePlatform::new");
    let space_a = platform.new_address_space().expect("space A");
    let space_b = platform.new_address_space().expect("space B");
    let vcpu = platform
        .new_vcpu(&VcpuConfig {
            id: VcpuId(103),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu");

    let code_addr = 0x0000_0000_0041_0000u64;
    // `add v0.2d, v0.2d, v1.2d; add v2.2d, v0.2d, v1.2d; svc #0`
    let insns = [
        arm64_helpers::INSN_ADD_V0_V0_V1_2D,
        arm64_helpers::INSN_ADD_V2_V0_V1_2D,
        arm64_helpers::INSN_SVC0,
    ];
    let code_a = arm64_helpers::map_code_page(&host, &platform, space_a, code_addr, &insns);
    let code_b = arm64_helpers::map_code_page(&host, &platform, space_b, code_addr, &insns);

    let make_fp = |base: u64, v0: [u64; 2], v1: [u64; 2], fpsr: u32, fpcr: u32| {
        let mut fp = FpState::default();
        for (i, slot) in fp.vregs.iter_mut().enumerate() {
            *slot = [
                base.wrapping_add((i as u64) * 3 + 1),
                base.wrapping_add((i as u64) * 5 + 2),
            ];
        }
        fp.vregs[0] = v0;
        fp.vregs[1] = v1;
        fp.fpsr = fpsr;
        fp.fpcr = fpcr;
        fp
    };

    let mut regs = Regs::default();
    regs.pt.x[8] = rvisor_kernel_arch::arm64::syscall::SYS_GETPID;

    // 1. Run in A with FP image X live in A's runner.
    let fp_x = make_fp(
        0xAAAA_0000,
        [100, 200],
        [300, 400],
        0x0800_0010,
        0x01C0_0000,
    );
    platform
        .set_fp_state(vcpu, &fp_x.to_le_bytes())
        .expect("set fp X");
    regs.pt.pc = code_addr;
    assert_eq!(platform.run(vcpu, space_a, &mut regs), Ok(Exit::Syscall));

    // 2. Reset, set Y, run in B then directly in A (no intervening get_fp_state so B's
    //    runner holds live FP and A's runner still holds the pre-reset stale owner entry).
    platform.reset_vcpu(vcpu).expect("reset_vcpu 1");
    let fp_y = make_fp(0xBBBB_0000, [10, 20], [30, 40], 0x0800_0000, 0x0180_0000);
    platform
        .set_fp_state(vcpu, &fp_y.to_le_bytes())
        .expect("set fp Y");

    regs.pt.pc = code_addr;
    assert_eq!(platform.run(vcpu, space_b, &mut regs), Ok(Exit::Syscall));
    regs.pt.pc = code_addr;
    assert_eq!(platform.run(vcpu, space_a, &mut regs), Ok(Exit::Syscall));

    let mut out = [0u8; FpState::SIZE];
    platform
        .get_fp_state(vcpu, &mut out)
        .expect("get fp after B->A");
    let got_ba = FpState::from_le_bytes(&out);
    assert_eq!(got_ba.vregs[0], [70, 100]);
    assert_eq!(got_ba.vregs[2], [100, 140]);
    for i in [1usize].into_iter().chain(3..32) {
        assert_eq!(got_ba.vregs[i], fp_y.vregs[i], "v{i} mismatch after B->A");
    }
    assert_eq!(got_ba.fpsr, fp_y.fpsr);
    assert_eq!(got_ba.fpcr, fp_y.fpcr);

    // 3. Also verify get_fp_state right after B, then after A.
    platform.reset_vcpu(vcpu).expect("reset_vcpu 2");
    let fp_y2 = make_fp(0xCCCC_0000, [5, 7], [11, 13], 0x0800_0010, 0x01C0_0000);
    platform
        .set_fp_state(vcpu, &fp_y2.to_le_bytes())
        .expect("set fp Y2");

    regs.pt.pc = code_addr;
    assert_eq!(platform.run(vcpu, space_b, &mut regs), Ok(Exit::Syscall));
    platform
        .get_fp_state(vcpu, &mut out)
        .expect("get fp after B");
    let got_b = FpState::from_le_bytes(&out);
    assert_eq!(got_b.vregs[0], [16, 20]);
    assert_eq!(got_b.vregs[2], [27, 33]);
    assert_eq!(got_b.vregs[31], fp_y2.vregs[31]);

    regs.pt.pc = code_addr;
    assert_eq!(platform.run(vcpu, space_a, &mut regs), Ok(Exit::Syscall));
    platform
        .get_fp_state(vcpu, &mut out)
        .expect("get fp after A");
    let got_a = FpState::from_le_bytes(&out);
    assert_eq!(got_a.vregs[0], [27, 33]);
    assert_eq!(got_a.vregs[2], [38, 46]);
    assert_eq!(got_a.vregs[31], fp_y2.vregs[31]);

    // 4. After reset_vcpu (with FP live in A), destroy A; get_fp_state, set_fp_state,
    //    and run in B must all succeed with nothing still pointing into A.
    platform.reset_vcpu(vcpu).expect("reset before destroy A");
    platform
        .destroy_address_space(space_a)
        .expect("destroy space A");
    platform
        .get_fp_state(vcpu, &mut out)
        .expect("get_fp_state after destroy A");
    let fp_y3 = make_fp(0xDDDD_0000, [1, 2], [3, 4], 0x0800_0000, 0x0180_0000);
    platform
        .set_fp_state(vcpu, &fp_y3.to_le_bytes())
        .expect("set_fp_state after destroy A");
    regs.pt.pc = code_addr;
    assert_eq!(platform.run(vcpu, space_b, &mut regs), Ok(Exit::Syscall));
    platform
        .get_fp_state(vcpu, &mut out)
        .expect("get_fp_state after run in B");
    let got_b3 = FpState::from_le_bytes(&out);
    assert_eq!(got_b3.vregs[0], [4, 6]);
    assert_eq!(got_b3.vregs[2], [7, 10]);
    assert_eq!(got_b3.vregs[31], fp_y3.vregs[31]);

    platform.destroy_vcpu(vcpu).expect("destroy_vcpu");
    platform
        .destroy_address_space(space_b)
        .expect("destroy space B");
    host.release_region(code_b.id).expect("release code B");
    host.release_region(code_a.id).expect("release code A");
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
#[test]
fn r3_ptrace_set_fp_state_cross_space_return_without_reset() {
    use rvisor_kernel_arch::Regs;
    use rvisor_kernel_arch::arm64::FpState;
    use rvisor_kernel_core::{Exit, Host, Platform, VcpuConfig, VcpuId};
    use rvisor_kernel_platform::{LinuxHost, PtracePlatform};

    let host = LinuxHost::new();
    let platform = PtracePlatform::new().expect("PtracePlatform::new");
    let space_a = platform.new_address_space().expect("space A");
    let space_b = platform.new_address_space().expect("space B");
    let vcpu = platform
        .new_vcpu(&VcpuConfig {
            id: VcpuId(104),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu");

    let code_addr = 0x0000_0000_0041_0000u64;
    // `add v0.2d, v0.2d, v1.2d; add v2.2d, v0.2d, v1.2d; svc #0`
    let insns = [
        arm64_helpers::INSN_ADD_V0_V0_V1_2D,
        arm64_helpers::INSN_ADD_V2_V0_V1_2D,
        arm64_helpers::INSN_SVC0,
    ];
    let code_a = arm64_helpers::map_code_page(&host, &platform, space_a, code_addr, &insns);
    let code_b = arm64_helpers::map_code_page(&host, &platform, space_b, code_addr, &insns);

    let make_fp = |base: u64, v0: [u64; 2], v1: [u64; 2], fpsr: u32, fpcr: u32| {
        let mut fp = FpState::default();
        for (i, slot) in fp.vregs.iter_mut().enumerate() {
            *slot = [
                base.wrapping_add((i as u64) * 3 + 1),
                base.wrapping_add((i as u64) * 5 + 2),
            ];
        }
        fp.vregs[0] = v0;
        fp.vregs[1] = v1;
        fp.fpsr = fpsr;
        fp.fpcr = fpcr;
        fp
    };

    let mut regs = Regs::default();
    regs.pt.x[8] = rvisor_kernel_arch::arm64::syscall::SYS_GETPID;

    // 1. Set X and run in A, leaving X' live on A's runner.
    let fp_x = make_fp(
        0xAAAA_0000,
        [100, 200],
        [300, 400],
        0x0800_0010,
        0x01C0_0000,
    );
    platform
        .set_fp_state(vcpu, &fp_x.to_le_bytes())
        .expect("set fp X");
    regs.pt.pc = code_addr;
    assert_eq!(platform.run(vcpu, space_a, &mut regs), Ok(Exit::Syscall));

    // 2. Without reset_vcpu or get_fp_state, set Y, run in B (Y -> Y'), then run directly
    //    in A (must continue from Y' -> Y'', not reuse X' or skip evicting B).
    let fp_y = make_fp(0xBBBB_0000, [10, 20], [30, 40], 0x0800_0000, 0x0180_0000);
    platform
        .set_fp_state(vcpu, &fp_y.to_le_bytes())
        .expect("set fp Y");
    regs.pt.pc = code_addr;
    assert_eq!(platform.run(vcpu, space_b, &mut regs), Ok(Exit::Syscall));
    regs.pt.pc = code_addr;
    assert_eq!(platform.run(vcpu, space_a, &mut regs), Ok(Exit::Syscall));

    let mut out = [0u8; FpState::SIZE];
    platform
        .get_fp_state(vcpu, &mut out)
        .expect("get fp after A->set_fp->B->A");
    let got = FpState::from_le_bytes(&out);
    assert_eq!(got.vregs[0], [70, 100]);
    assert_eq!(got.vregs[2], [100, 140]);
    for i in [1usize].into_iter().chain(3..32) {
        assert_eq!(got.vregs[i], fp_y.vregs[i], "v{i} mismatch after B->A");
    }
    assert_eq!(got.fpsr, fp_y.fpsr);
    assert_eq!(got.fpcr, fp_y.fpcr);

    platform.destroy_vcpu(vcpu).expect("destroy_vcpu");
    platform
        .destroy_address_space(space_b)
        .expect("destroy space B");
    platform
        .destroy_address_space(space_a)
        .expect("destroy space A");
    host.release_region(code_b.id).expect("release code B");
    host.release_region(code_a.id).expect("release code A");
}
