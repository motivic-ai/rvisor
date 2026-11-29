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
        BackingId, ExtentRun, GuestRange, Host, HostRegion, MapSource, Platform, Prot,
    };
    use rvisor_kernel_platform::{LinuxHost, PtraceAddressSpace, PtracePlatform};

    // Verified AArch64 instruction encodings (little-endian).
    pub const INSN_SVC0: u32 = 0xD400_0001;
    pub const INSN_NOP: u32 = 0xD503_201F;
    pub const INSN_BRK0: u32 = 0xD420_0000;
    pub const INSN_UDF0: u32 = 0x0000_0000;
    pub const INSN_B_SELF: u32 = 0x1400_0000;
    pub const INSN_LDR_X1_X0: u32 = 0xF940_0001;
    pub const INSN_STR_X1_X0: u32 = 0xF900_0001;
    pub const INSN_MRS_X9_TPIDR_EL0: u32 = 0xD53B_D049;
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
        space: &PtraceAddressSpace,
        guest_addr: u64,
        insns: &[u32],
    ) -> HostRegion {
        let region = host.alloc_region(4096).expect("alloc code page");
        write_insns(&region, insns);
        platform
            .map(
                space,
                GuestRange::new(guest_addr, 4096),
                MapSource::Extents(ExtentRun {
                    backing: BackingId(region.id.0),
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

    // 1. Allocate zero-initialized anonymous region (`memfd_create` + `MAP_SHARED`).
    let anon = host.alloc_region(4096 * 2).expect("alloc_region");
    assert!(anon.len >= 4096 * 2);
    assert_eq!(anon.base % page_size, 0);
    // Verify zero-initialization and read/write access.
    for i in 0..8192 {
        // SAFETY: `anon.base` is mapped RW for `anon.len` bytes.
        let b = unsafe { *((anon.base as *const u8).add(i)) };
        assert_eq!(b, 0, "anonymous region byte {i} must start zeroed");
    }
    unsafe {
        *(anon.base as *mut u64) = 0xDEAD_BEEF_CAFE_BABE;
        assert_eq!(*(anon.base as *const u64), 0xDEAD_BEEF_CAFE_BABE);
    }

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

    // 3. Monotonic and realtime clocks advance.
    let m1 = host.monotonic_nanos();
    let r1 = host.realtime_nanos();
    assert!(
        r1 > 1_500_000_000_000_000_000,
        "realtime clock should be after 2017"
    );
    thread::sleep(Duration::from_millis(2));
    let m2 = host.monotonic_nanos();
    let r2 = host.realtime_nanos();
    assert!(m2 > m1, "monotonic clock must advance ({m1} -> {m2})");
    assert!(r2 >= r1, "realtime clock must advance ({r1} -> {r2})");

    // 4. Release regions cleanly and verify double-release returns NotFound.
    host.release_region(priv_region.id)
        .expect("release private region");
    assert_eq!(
        host.release_region(priv_region.id),
        Err(HostError::NotFound)
    );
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
    let mut vcpu = platform
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_feature_mask: [0; 4],
        })
        .expect("new_vcpu");

    let code_addr = 0x0000_0000_0040_0000u64;
    // Read hardware TPIDR_EL0 into x9 inside guest code, then issue `svc #0`.
    let code_region = arm64_helpers::map_code_page(
        &host,
        &platform,
        &space,
        code_addr,
        &[
            arm64_helpers::INSN_MRS_X9_TPIDR_EL0,
            arm64_helpers::INSN_SVC0,
        ],
    );

    let tls_val = 0x0000_1234_5678_9AB0u64;
    let mut regs = Regs::default();
    regs.general.pt.pc = code_addr;
    regs.general.pt.sp = 0x0000_0000_0050_0000;
    regs.general.pt.x[8] = rvisor_kernel_arch::arm64::syscall::SYS_WRITE;
    regs.general.pt.x[0] = 1;
    regs.general.pt.x[1] = 0x1111_2222_3333_4444;
    regs.general.pt.x[2] = 13;
    regs.general.pt.x[3] = 0x3333;
    regs.general.pt.x[4] = 0x4444;
    regs.general.pt.x[5] = 0x5555;
    regs.general.pt.x[7] = 0x7777_8888_9999_AAAA;
    regs.general.tpidr_el0 = tls_val;

    let exit = platform
        .run(&mut vcpu, &space, &mut regs)
        .expect("Platform::run");
    assert_eq!(exit, Exit::Syscall);
    assert_eq!(regs.general.pt.pc, code_addr + 8);
    assert_eq!(
        regs.general.pt.x[8],
        rvisor_kernel_arch::arm64::syscall::SYS_WRITE
    );
    assert_eq!(regs.general.pt.x[0], 1);
    assert_eq!(regs.general.pt.x[1], 0x1111_2222_3333_4444);
    assert_eq!(regs.general.pt.x[2], 13);
    assert_eq!(regs.general.pt.x[3], 0x3333);
    assert_eq!(regs.general.pt.x[4], 0x4444);
    assert_eq!(regs.general.pt.x[5], 0x5555);
    assert_eq!(regs.general.pt.x[7], 0x7777_8888_9999_AAAA);
    // Guest `mrs x9, tpidr_el0` observed the exact TLS value loaded via NT_ARM_TLS.
    assert_eq!(regs.general.pt.x[9], tls_val);
    assert_eq!(regs.general.tpidr_el0, tls_val);

    host.release_region(code_region.id).expect("release code");
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
#[test]
fn r3_ptrace_preserves_fp_state_across_guest_run() {
    use rvisor_kernel_arch::Regs;
    use rvisor_kernel_core::{Exit, Host, Platform, VcpuConfig, VcpuId};
    use rvisor_kernel_platform::{LinuxHost, PtracePlatform};

    let host = LinuxHost::new();
    let platform = PtracePlatform::new().expect("PtracePlatform::new");
    let space = platform.new_address_space().expect("new_address_space");
    let mut vcpu = platform
        .new_vcpu(&VcpuConfig {
            id: VcpuId(2),
            cpu_feature_mask: [0; 4],
        })
        .expect("new_vcpu");

    let code_addr = 0x0000_0000_0041_0000u64;
    // Execute `add v2.2d, v0.2d, v1.2d` then `svc #0`: proves v0/v1 were loaded
    // into hardware NEON registers, v2 was computed and read back, and v3..v31
    // plus fpsr/fpcr were faithfully preserved via NT_PRFPREG.
    let code_region = arm64_helpers::map_code_page(
        &host,
        &platform,
        &space,
        code_addr,
        &[
            arm64_helpers::INSN_ADD_V2_V0_V1_2D,
            arm64_helpers::INSN_SVC0,
        ],
    );

    let mut regs = Regs::default();
    regs.general.pt.pc = code_addr;
    regs.general.pt.x[8] = rvisor_kernel_arch::arm64::syscall::SYS_GETPID;
    for (i, slot) in regs.fp.vregs.iter_mut().enumerate() {
        *slot = [
            0x0100_0000_0000_0001u64.wrapping_mul((i + 1) as u64),
            0x0200_0000_0000_0003u64.wrapping_mul((i + 1) as u64),
        ];
    }
    regs.fp.vregs[0] = [10, 20];
    regs.fp.vregs[1] = [30, 40];
    // Valid architectural FPSR (QC/IDC/IXC sticky flags) and FPCR (FZ=1, RMode=RZ).
    regs.fp.fpsr = 0x0800_0010;
    regs.fp.fpcr = 0x01C0_0000;
    let initial_fp = regs.fp;

    let exit = platform
        .run(&mut vcpu, &space, &mut regs)
        .expect("Platform::run");
    assert_eq!(exit, Exit::Syscall);
    assert_eq!(regs.fp.vregs[0], [10, 20]);
    assert_eq!(regs.fp.vregs[1], [30, 40]);
    assert_eq!(
        regs.fp.vregs[2],
        [40, 60],
        "hardware NEON add v2.2d, v0.2d, v1.2d result"
    );
    for i in 3..32 {
        assert_eq!(
            regs.fp.vregs[i], initial_fp.vregs[i],
            "NEON register v{i} must be preserved"
        );
    }
    assert_eq!(regs.fp.fpsr, initial_fp.fpsr);
    assert_eq!(regs.fp.fpcr, initial_fp.fpcr);
    assert_eq!(regs.fp._reserved, [0, 0]);

    host.release_region(code_region.id).expect("release code");
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
#[test]
fn r3_ptrace_surfaces_fault_address_and_signal_info() {
    use rvisor_kernel_abi::signal::{SIGILL, SIGTRAP};
    use rvisor_kernel_arch::Regs;
    use rvisor_kernel_core::{Access, Exit, Host, Platform, VcpuConfig, VcpuId};
    use rvisor_kernel_platform::{LinuxHost, PtracePlatform};

    let host = LinuxHost::new();
    let platform = PtracePlatform::new().expect("PtracePlatform::new");
    let space = platform.new_address_space().expect("new_address_space");
    let mut vcpu = platform
        .new_vcpu(&VcpuConfig {
            id: VcpuId(3),
            cpu_feature_mask: [0; 4],
        })
        .expect("new_vcpu");

    let code_addr = 0x0000_0000_0042_0000u64;
    // Offset 0: `ldr x1, [x0]` (data fault on unmapped address)
    // Offset 4: `brk #0`       (synchronous SIGTRAP)
    // Offset 8: `udf #0`       (synchronous SIGILL)
    let code_region = arm64_helpers::map_code_page(
        &host,
        &platform,
        &space,
        code_addr,
        &[
            arm64_helpers::INSN_LDR_X1_X0,
            arm64_helpers::INSN_BRK0,
            arm64_helpers::INSN_UDF0,
        ],
    );

    // 1. Unmapped memory dereference -> Exit::Fault with exact faulting address.
    let fault_target = 0x0000_0000_1234_5678u64;
    let mut regs = Regs::default();
    regs.general.pt.pc = code_addr;
    regs.general.pt.x[0] = fault_target;

    let exit = platform
        .run(&mut vcpu, &space, &mut regs)
        .expect("fault run");
    assert_eq!(
        exit,
        Exit::Fault {
            addr: fault_target,
            access: Access::UNKNOWN,
        }
    );
    assert_eq!(regs.general.pt.pc, code_addr);

    // 2. Synchronous `brk #0` trap -> Exit::Signal(SIGTRAP) with non-zero kernel si_code and exact pc addr.
    regs.general.pt.pc = code_addr + 4;
    let exit = platform.run(&mut vcpu, &space, &mut regs).expect("brk run");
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
    regs.general.pt.pc = code_addr + 8;
    let exit = platform.run(&mut vcpu, &space, &mut regs).expect("udf run");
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
        Access, BackingId, Exit, ExtentRun, GuestRange, Host, MapSource, Platform, Prot,
        VcpuConfig, VcpuId,
    };
    use rvisor_kernel_platform::{LinuxHost, PtracePlatform};

    let host = LinuxHost::new();
    let platform = PtracePlatform::new().expect("PtracePlatform::new");
    let space = platform.new_address_space().expect("new_address_space");
    let stub_pid = space.stub_pid();
    assert!(Path::new(&format!("/proc/{stub_pid}")).exists());

    let vcpu_id = VcpuId(4);
    let mut vcpu = platform
        .new_vcpu(&VcpuConfig {
            id: vcpu_id,
            cpu_feature_mask: [0; 4],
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
        &space,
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

    let data_region = host.alloc_region(4096).expect("alloc data page");
    platform
        .map(
            &space,
            GuestRange::new(data_addr, 4096),
            MapSource::Extents(ExtentRun {
                backing: BackingId(data_region.id.0),
                offset: 0,
                len: 4096,
            }),
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map RW data page");

    // (1a) RW write succeeds and is immediately visible in warden memory.
    let mut regs = Regs::default();
    regs.general.pt.pc = code_addr;
    regs.general.pt.x[0] = data_addr + 0x10;
    regs.general.pt.x[1] = 0xCAFE_F00D_1234_5678;
    assert_eq!(
        platform.run(&mut vcpu, &space, &mut regs),
        Ok(Exit::Syscall)
    );
    let observed = unsafe { *((data_region.base + 0x10) as *const u64) };
    assert_eq!(observed, 0xCAFE_F00D_1234_5678);

    // (1b) Protect to READ-only: write must fault, read must still succeed.
    platform
        .protect(&space, GuestRange::new(data_addr, 4096), Prot::READ)
        .expect("protect READ");

    regs.general.pt.pc = code_addr;
    regs.general.pt.x[0] = data_addr + 0x10;
    regs.general.pt.x[1] = 0x1111_2222_3333_4444;
    assert_eq!(
        platform.run(&mut vcpu, &space, &mut regs),
        Ok(Exit::Fault {
            addr: data_addr + 0x10,
            access: Access::UNKNOWN,
        })
    );

    regs.general.pt.pc = code_addr + 8;
    regs.general.pt.x[0] = data_addr + 0x10;
    regs.general.pt.x[1] = 0;
    assert_eq!(
        platform.run(&mut vcpu, &space, &mut regs),
        Ok(Exit::Syscall)
    );
    assert_eq!(regs.general.pt.x[1], 0xCAFE_F00D_1234_5678);

    // (1c) Unmap data page: even a read must now fault.
    platform
        .unmap(&space, GuestRange::new(data_addr, 4096))
        .expect("unmap data page");

    regs.general.pt.pc = code_addr + 8;
    regs.general.pt.x[0] = data_addr + 0x10;
    assert_eq!(
        platform.run(&mut vcpu, &space, &mut regs),
        Ok(Exit::Fault {
            addr: data_addr + 0x10,
            access: Access::UNKNOWN,
        })
    );

    // (2) Run infinite loop on thread A and kick from thread B.
    let mut spin_regs = Regs::default();
    spin_regs.general.pt.pc = code_addr + 16;

    let kick_elapsed = thread::scope(|s| {
        let runner = s.spawn(|| platform.run(&mut vcpu, &space, &mut spin_regs));
        thread::sleep(Duration::from_millis(10));
        let start = Instant::now();
        platform.kick(vcpu_id).expect("Platform::kick");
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

    // (3) Drop vCPU and address space; verify stub process is reaped with zero zombies.
    drop(vcpu);
    drop(space);
    assert!(
        !Path::new(&format!("/proc/{stub_pid}")).exists(),
        "stub process /proc/{stub_pid} must be completely reaped after drop"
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
        BackingId, ExtentRun, GuestRange, Host, MapSource, Platform, PlatformError, Prot,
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
    assert!(
        ARM64_LAYOUT
            .stub_reserved
            .contains(platform.stub_page_addr())
    );

    let region = host.alloc_region(4096 * 2).expect("alloc region");
    let one_page = MapSource::Extents(ExtentRun {
        backing: BackingId(region.id.0),
        offset: 0,
        len: 4096,
    });
    let two_pages = MapSource::Extents(ExtentRun {
        backing: BackingId(region.id.0),
        offset: 0,
        len: 8192,
    });

    // Reject low_reserved (exact & straddling).
    assert_eq!(
        platform.map(&space, GuestRange::new(0, 4096), one_page, Prot::READ),
        Err(PlatformError::InvalidAddress)
    );
    assert_eq!(
        platform.map(
            &space,
            GuestRange::new(ARM64_LAYOUT.low_reserved.end - 4096, 8192),
            two_pages,
            Prot::READ,
        ),
        Err(PlatformError::InvalidAddress)
    );

    // Reject stub_reserved.
    assert_eq!(
        platform.map(
            &space,
            GuestRange::new(ARM64_LAYOUT.stub_reserved.start, 4096),
            one_page,
            Prot::READ,
        ),
        Err(PlatformError::InvalidAddress)
    );
    assert_eq!(
        platform.protect(
            &space,
            GuestRange::new(ARM64_LAYOUT.stub_reserved.start, 4096),
            Prot::READ,
        ),
        Err(PlatformError::InvalidAddress)
    );
    assert_eq!(
        platform.unmap(
            &space,
            GuestRange::new(ARM64_LAYOUT.stub_reserved.start, 4096),
        ),
        Err(PlatformError::InvalidAddress)
    );

    // Reject non-trampoline pages inside vdso_reserved.
    assert_eq!(
        platform.map(
            &space,
            GuestRange::new(ARM64_LAYOUT.sigreturn_trampoline_page + 4096, 4096),
            one_page,
            Prot::READ,
        ),
        Err(PlatformError::InvalidAddress)
    );

    // Permit sigreturn_trampoline_page (map, protect, unmap).
    let tramp = GuestRange::new(ARM64_LAYOUT.sigreturn_trampoline_page, 4096);
    platform
        .map(&space, tramp, one_page, Prot::READ.union(Prot::EXEC))
        .expect("sigreturn_trampoline_page must be mappable");
    platform
        .protect(&space, tramp, Prot::READ)
        .expect("sigreturn_trampoline_page must be protectable");
    platform
        .unmap(&space, tramp)
        .expect("sigreturn_trampoline_page must be unmappable");

    host.release_region(region.id).expect("release region");
}
