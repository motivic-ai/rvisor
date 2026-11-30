//! Additional unit, edge-case, concurrency, and measurement tests for Package R3.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use rvisor_kernel_core::{Host, HostError};
use rvisor_kernel_platform::{BackingRegistry, PortableHost};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let pid = std::process::id();
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rvisor-{prefix}-{pid}-{seq}"));
        fs::create_dir_all(&path).expect("create unique temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn portable_host_alloc_private_dirty_clocks_and_console() {
    let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
    let cap_clone = Arc::clone(&captured);
    let host = PortableHost::new().with_console_sink(Arc::new(move |bytes| {
        cap_clone.lock().unwrap().extend_from_slice(bytes);
    }));

    assert_eq!(host.page_size(), 4096);
    assert_eq!(host.alloc_region(0), Err(HostError::InvalidArgument));

    let anon = host.alloc_region(123).expect("alloc rounds up to page");
    assert_eq!(anon.len, 4096);
    assert_eq!(anon.base % 4096, 0);

    let mut bm = [u64::MAX];
    assert_eq!(host.dirty_pages(anon.id, 0, 1, &mut bm), Ok(0));
    assert_eq!(bm[0] & 1, 0);
    // SAFETY: `anon.base` points to 4096 writable bytes.
    unsafe { *(anon.base as *mut u8) = 42 };
    assert_eq!(host.dirty_pages(anon.id, 0, 1, &mut bm), Ok(1));
    assert_eq!(bm[0] & 1, 1);

    // Private read-only source mapping from temp file.
    let tmp = TempDir::new("portable-host");
    let path = tmp.path().join("data.bin");
    let mut bytes = vec![0x11u8; 4096 * 3];
    bytes[4096..8192].fill(0x22);
    bytes[8192..].fill(0x33);
    fs::write(&path, &bytes).expect("write temp file");

    let src = host.register_readonly_path(&path).expect("register path");
    let priv_r = host
        .map_readonly_private(src, 0, 4096 * 3)
        .expect("map_readonly_private");

    // Read page 1, write page 2.
    let b1 = unsafe { *((priv_r.base as *const u8).add(4096)) };
    assert_eq!(b1, 0x22);
    unsafe { *((priv_r.base as *mut u8).add(8192 + 7)) = 0x99 };

    let mut pbm = [u64::MAX];
    assert_eq!(host.dirty_pages(priv_r.id, 0, 3, &mut pbm), Ok(1));
    assert_eq!(pbm[0] & 0b111, 0b100);

    // Out-of-bounds and short-bitmap validation.
    assert_eq!(
        host.dirty_pages(priv_r.id, 2, 2, &mut pbm),
        Err(HostError::InvalidArgument)
    );
    assert_eq!(
        host.dirty_pages(priv_r.id, 0, 3, &mut []),
        Err(HostError::InvalidArgument)
    );

    // Console sink + clocks + random + discard_pages.
    host.write_console(b"hello portable");
    assert_eq!(&*captured.lock().unwrap(), b"hello portable");
    let m1 = host.monotonic_nanos();
    let m2 = host.monotonic_nanos();
    assert!(m2 >= m1);
    assert!(host.boottime_nanos() >= m1);
    assert!(host.realtime_nanos() > 1_500_000_000_000_000_000);

    let mut rnd = [0u8; 32];
    host.fill_random(&mut rnd).expect("portable fill_random");
    assert!(rnd.iter().any(|&b| b != 0));

    host.discard_pages(anon.id, 0, 1)
        .expect("portable discard_pages");
    assert_eq!(host.dirty_pages(anon.id, 0, 1, &mut bm), Ok(0));
    assert_eq!(
        host.discard_pages(priv_r.id, 0, 0),
        Err(HostError::Unsupported)
    );

    let backing = host.alloc_backing(4096).expect("portable alloc_backing");
    unsafe { *(backing.base as *mut u8) = 0x77 };
    assert_eq!(host.dirty_pages(backing.id, 0, 1, &mut bm), Ok(1));
    host.discard_pages(backing.id, 0, 1)
        .expect("portable discard backing");
    assert_eq!(host.dirty_pages(backing.id, 0, 1, &mut bm), Ok(0));
    host.release_region(backing.id).expect("release backing");

    host.release_region(priv_r.id).expect("release priv");
    host.release_region(anon.id).expect("release anon");
    host.unregister_source(src).expect("unregister source");
}

#[test]
fn backing_registry_ids_are_globally_unique_across_hosts() {
    let h1 = PortableHost::new();
    let h2 = PortableHost::new();
    let r1 = h1.alloc_region(4096).expect("r1");
    let r2 = h2.alloc_region(4096).expect("r2");
    assert_ne!(r1.id, r2.id);
    assert!(r1.id.0 >= 1 && r2.id.0 > r1.id.0);
    assert!(BackingRegistry::next_id() > r2.id.0);
    h1.release_region(r1.id).unwrap();
    h2.release_region(r2.id).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn linux_host_validation_multiword_bitmap_console_and_drop_cleanup() {
    use rvisor_kernel_platform::LinuxHost;

    let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
    let cap_clone = Arc::clone(&captured);
    let registry = Arc::new(BackingRegistry::new());

    let region_id;
    {
        let host = LinuxHost::with_registry(Arc::clone(&registry)).with_console_sink(Arc::new(
            move |bytes| {
                cap_clone.lock().unwrap().extend_from_slice(bytes);
            },
        ));
        host.write_console(b"linux-console");
        assert_eq!(&*captured.lock().unwrap(), b"linux-console");

        // Zero-length rejection.
        assert_eq!(host.alloc_region(0), Err(HostError::InvalidArgument));
        assert_eq!(host.alloc_backing(0), Err(HostError::InvalidArgument));

        // Multi-word bitmap (> 64 pages = 70 pages) on a private file mapping.
        let tmp = TempDir::new("linux-multiword");
        let path = tmp.path().join("big.bin");
        let ps = host.page_size();
        let num_host_pages = 70;
        let data = vec![0x7Au8; ps * num_host_pages];
        fs::write(&path, &data).expect("write big file");

        let rw = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .expect("open rw");
        assert_eq!(
            host.register_readonly_file(rw),
            Err(HostError::InvalidArgument)
        );

        let src = host.register_readonly_path(&path).expect("register big");
        let reg = host
            .map_readonly_private(src, 0, ps * num_host_pages)
            .expect("map big private");
        region_id = reg.id;
        assert!(registry.get(reg.id).is_some());

        // Dirty host pages 0, 63, and 69.
        for hp in [0usize, 63, 69] {
            unsafe { *((reg.base as *mut u8).add(hp * ps)) = 0xFF };
        }
        // Read-only touch host page 5 (must remain clean).
        let _ = unsafe { *((reg.base as *const u8).add(5 * ps)) };

        let pages_per_hp = ps / 4096;
        let total_4k = num_host_pages * pages_per_hp;
        let mut bm = vec![u64::MAX; total_4k.div_ceil(64)];
        let count = host
            .dirty_pages(reg.id, 0, total_4k, &mut bm)
            .expect("dirty_pages multiword");
        assert_eq!(count, 3 * pages_per_hp);

        for hp in 0..num_host_pages {
            let p = hp * pages_per_hp;
            let bit = (bm[p / 64] >> (p % 64)) & 1;
            let expected = u64::from(matches!(hp, 0 | 63 | 69));
            assert_eq!(bit, expected, "host page {hp} dirty bit mismatch");
        }

        // Validation errors.
        assert_eq!(
            host.dirty_pages(reg.id, total_4k, 1, &mut bm),
            Err(HostError::InvalidArgument)
        );
        assert_eq!(
            host.dirty_pages(reg.id, 0, total_4k, &mut bm[..1]),
            Err(HostError::InvalidArgument)
        );
        assert_eq!(
            host.dirty_pages(rvisor_kernel_core::RegionId(u64::MAX), 0, 1, &mut bm),
            Err(HostError::NotFound)
        );

        // Intentionally drop `host` without calling `release_region` to verify
        // Drop deregisters and cleans up every owned region and source.
    }

    assert!(
        registry.get(region_id).is_none(),
        "LinuxHost::drop must deregister all owned regions"
    );
    assert!(registry.is_empty());
}

#[cfg(target_os = "linux")]
#[test]
fn linux_host_pagemap_scan_and_discard_multiword_parity() {
    use rvisor_kernel_platform::LinuxHost;

    let host = LinuxHost::new();
    let ps = host.page_size();
    let pages_per_hp = ps / 4096;
    let num_hp = 80usize;
    let total_4k = num_hp * pages_per_hp;
    let bytes = num_hp * ps;

    for (label, region) in [
        (
            "PrivateAnon",
            host.alloc_region(bytes).expect("alloc_region"),
        ),
        (
            "SharedMemfd",
            host.alloc_backing(bytes).expect("alloc_backing"),
        ),
    ] {
        // 1. Untouched region starts completely clean.
        let mut bm = vec![u64::MAX; total_4k.div_ceil(64)];
        let clean = host
            .dirty_pages(region.id, 0, total_4k, &mut bm)
            .expect("clean scan");
        assert_eq!(clean, 0, "{label}: untouched region must be clean");
        for p in 0..total_4k {
            assert_eq!((bm[p / 64] >> (p % 64)) & 1, 0);
        }

        // 2. Dirty sparse + contiguous host pages spanning multiple 64-bit bitmap words.
        let touched = [0usize, 1, 2, 31, 63, 64, 65, 79];
        for &hp in &touched {
            // SAFETY: `region.base` is mapped RW for `bytes`.
            unsafe { *((region.base as *mut u8).add(hp * ps)) = 0xAB };
        }

        bm.fill(u64::MAX);
        let dirty = host
            .dirty_pages(region.id, 0, total_4k, &mut bm)
            .expect("dirty scan");
        assert_eq!(
            dirty,
            touched.len() * pages_per_hp,
            "{label}: unexpected dirty page count"
        );
        for hp in 0..num_hp {
            let expected = u64::from(touched.contains(&hp));
            for sub in 0..pages_per_hp {
                let p = hp * pages_per_hp + sub;
                let bit = (bm[p / 64] >> (p % 64)) & 1;
                assert_eq!(bit, expected, "{label}: mismatch at 4 KiB page {p}");
            }
        }

        // 3. Subrange scan starting mid-word (`page_offset = 60 * pages_per_hp`).
        let sub_off = 60 * pages_per_hp;
        let sub_cnt = 10 * pages_per_hp; // host pages 60..70 (contains 63, 64, 65)
        let mut sub_bm = vec![u64::MAX; sub_cnt.div_ceil(64)];
        let sub_dirty = host
            .dirty_pages(region.id, sub_off, sub_cnt, &mut sub_bm)
            .expect("subrange scan");
        assert_eq!(sub_dirty, 3 * pages_per_hp, "{label}: subrange count");
        for rel_hp in 0..10 {
            let expected = u64::from(matches!(60 + rel_hp, 63..=65));
            let p = rel_hp * pages_per_hp;
            assert_eq!((sub_bm[p / 64] >> (p % 64)) & 1, expected);
        }

        // 4. Discarding host page 64 clears its dirty bit and zero-refaults it.
        host.discard_pages(region.id, 64 * pages_per_hp, pages_per_hp)
            .expect("discard_pages");
        bm.fill(0);
        let after_discard = host
            .dirty_pages(region.id, 0, total_4k, &mut bm)
            .expect("scan after discard");
        assert_eq!(
            after_discard,
            (touched.len() - 1) * pages_per_hp,
            "{label}: discard_pages must clear page 64"
        );
        let p64 = 64 * pages_per_hp;
        assert_eq!((bm[p64 / 64] >> (p64 % 64)) & 1, 0);

        host.release_region(region.id).expect("release_region");
    }
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
mod arm64_ptrace_tests {
    use super::*;
    use std::thread;
    use std::time::{Duration, Instant};

    use rvisor_kernel_abi::errno::Errno;
    use rvisor_kernel_arch::Regs;
    use rvisor_kernel_arch::arm64::ARM64_LAYOUT;
    use rvisor_kernel_core::{
        Access, Exit, ExtentRun, GuestRange, Host, HostRegion, MapSource, Platform, Prot, RegionId,
        SpaceId, VcpuConfig, VcpuId,
    };
    use rvisor_kernel_platform::{LinuxHost, PtracePlatform};

    const INSN_SVC0: u32 = 0xD400_0001;
    const INSN_NOP: u32 = 0xD503_201F;
    const INSN_B_SELF: u32 = 0x1400_0000;
    const INSN_B_BACK1: u32 = 0x17FF_FFFF;
    const INSN_B_BACK2: u32 = 0x17FF_FFFE;
    const INSN_ADD_X0_1: u32 = 0x9100_0400;
    const INSN_LDR_X1_X0: u32 = 0xF940_0001;
    const INSN_STR_X1_X0: u32 = 0xF900_0001;
    const INSN_STR_X1_X2: u32 = 0xF900_0041;

    fn write_insns(region: &HostRegion, insns: &[u32]) {
        let dst = region.base as *mut u32;
        for (i, &w) in insns.iter().enumerate() {
            unsafe { dst.add(i).write_volatile(w) };
        }
    }

    fn map_code(
        host: &LinuxHost,
        platform: &PtracePlatform,
        space: SpaceId,
        addr: u64,
        insns: &[u32],
    ) -> HostRegion {
        let region = host.alloc_backing(4096).expect("alloc code");
        write_insns(&region, insns);
        platform
            .map(
                space,
                GuestRange::new(addr, 4096),
                MapSource::Extents(ExtentRun {
                    region: region.id,
                    offset: 0,
                    len: 4096,
                }),
                Prot::READ.union(Prot::EXEC),
            )
            .expect("map code");
        region
    }

    #[test]
    fn arm64_ptrace_preserves_x7_across_svc() {
        let host = LinuxHost::new();
        let platform = PtracePlatform::new().expect("PtracePlatform::new");
        let space = platform.new_address_space().expect("space");
        let vcpu = platform
            .new_vcpu(&VcpuConfig {
                id: VcpuId(100),
                cpu_features: Default::default(),
            })
            .expect("vcpu");

        let code_addr = 0x0000_0000_0100_0000u64;
        let code = map_code(&host, &platform, space, code_addr, &[INSN_SVC0, INSN_SVC0]);

        let mut regs = Regs::default();
        regs.pt.pc = code_addr;
        regs.pt.x[8] = 172; // getpid
        regs.pt.x[7] = 0x7777_7777_7777_7777;

        let exit = platform.run(vcpu, space, &mut regs).expect("run 1");
        assert_eq!(exit, Exit::Syscall);
        assert_eq!(regs.pt.pc, code_addr + 4);
        assert_eq!(
            regs.pt.x[7], 0x7777_7777_7777_7777,
            "arm64 PTRACE_SYSEMU must preserve x7 via signal-delivery workaround"
        );

        // Also check resuming into a second `svc #0` keeps x7 intact.
        regs.pt.x[7] = 0xAABB_CCDD_EEFF_0011;
        let exit2 = platform.run(vcpu, space, &mut regs).expect("run 2");
        assert_eq!(exit2, Exit::Syscall);
        assert_eq!(regs.pt.pc, code_addr + 8);
        assert_eq!(regs.pt.x[7], 0xAABB_CCDD_EEFF_0011);

        platform.destroy_vcpu(vcpu).unwrap();
        platform.destroy_address_space(space).unwrap();
        host.release_region(code.id).unwrap();
    }

    #[test]
    fn arm64_ptrace_prevents_false_pc_rewind_on_restart_errnos() {
        let host = LinuxHost::new();
        let platform = PtracePlatform::new().expect("PtracePlatform::new");
        let space = platform.new_address_space().expect("space");
        let vcpu = platform
            .new_vcpu(&VcpuConfig {
                id: VcpuId(101),
                cpu_features: Default::default(),
            })
            .expect("vcpu");

        let code_addr = 0x0000_0000_0101_0000u64;
        // Two consecutive `svc #0` instructions so we can also test resuming after each.
        let code = map_code(
            &host,
            &platform,
            space,
            code_addr,
            &[INSN_SVC0, INSN_NOP, INSN_SVC0],
        );

        let restart_values = [
            (-Errno::ERESTARTSYS.raw() as i64) as u64, // -512 (sign-extended)
            ((-Errno::ERESTARTSYS.raw()) as u32) as u64, // -512 (zero-extended 32-bit!)
            (-Errno::ERESTARTNOINTR.raw() as i64) as u64, // -513
            (-Errno::ERESTARTNOHAND.raw() as i64) as u64, // -514
            (-Errno::ERESTART_RESTARTBLOCK.raw() as i64) as u64, // -516
        ];

        for (idx, &x0_val) in restart_values.iter().enumerate() {
            let mut regs = Regs::default();
            regs.pt.pc = code_addr;
            regs.pt.x[8] = 172; // non-negative syscall number
            regs.pt.x[0] = x0_val;
            regs.pt.x[7] = 0x1234_5678_9ABC_DEF0;

            let exit = platform.run(vcpu, space, &mut regs).expect("run 1");
            assert_eq!(exit, Exit::Syscall);
            assert_eq!(
                regs.pt.pc,
                code_addr + 4,
                "case {idx} (x0={x0_val:#x}): pc must remain right after svc #0, not rewound!"
            );
            assert_eq!(regs.pt.x[0], x0_val);
            assert_eq!(regs.pt.x[7], 0x1234_5678_9ABC_DEF0);
            assert_eq!(regs.pt.x[8], 172);

            // Emulate syscall returning 0 and resume to the second `svc #0` at +8.
            regs.pt.x[0] = 0;
            let exit2 = platform.run(vcpu, space, &mut regs).expect("run 2");
            assert_eq!(exit2, Exit::Syscall);
            assert_eq!(
                regs.pt.pc,
                code_addr + 12,
                "case {idx}: resuming after restart-code syscall must advance to second svc #0"
            );
            assert_eq!(
                regs.pt.x[8], 172,
                "case {idx}: x8 must not be overwritten on subsequent run"
            );
        }

        // Regression (M3a): negative syscall number `w8 < -1` (e.g., `x8 = -2`) with
        // `x0 = -ERESTARTSYS (-512)`. Linux `in_syscall(regs)` checks `syscallno != -1`
        // (not `>= 0`), so clearing `NT_ARM_SYSTEM_CALL = -1` is required to prevent a
        // false PC rewind while preserving both `x8` and `x7`.
        {
            let neg_x8 = (-2i64) as u64;
            let erestartsys = (-Errno::ERESTARTSYS.raw() as i64) as u64;
            let mut regs = Regs::default();
            regs.pt.pc = code_addr;
            regs.pt.x[8] = neg_x8;
            regs.pt.x[0] = erestartsys;
            regs.pt.x[7] = 0x5555_6666_7777_8888;

            assert_eq!(platform.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
            assert_eq!(
                regs.pt.pc,
                code_addr + 4,
                "negative x8=-2 with x0=-512 must not suffer false PC rewind"
            );
            assert_eq!(regs.pt.x[8], neg_x8);
            assert_eq!(regs.pt.x[0], erestartsys);
            assert_eq!(regs.pt.x[7], 0x5555_6666_7777_8888);
        }

        // Regression (M3b): `x8 = 172`, `x0 = -ERESTART_RESTARTBLOCK (-516)` followed by
        // `regs.prepare_syscall_restart()` and another `platform.run()`. Without clearing
        // `NT_ARM_SYSTEM_CALL = -1`, Linux's `do_signal()` rewrites `x8 = 128`
        // (`SYS_RESTART_SYSCALL`) when resuming out of the signal-delivery-stop.
        {
            let restartblock = (-Errno::ERESTART_RESTARTBLOCK.raw() as i64) as u64;
            let mut regs = Regs::default();
            regs.pt.pc = code_addr;
            regs.pt.x[8] = 172;
            regs.pt.x[0] = restartblock;
            regs.pt.x[7] = 0x9999_AAAA_BBBB_CCCC;

            assert_eq!(platform.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
            assert_eq!(regs.pt.pc, code_addr + 4);
            assert_eq!(regs.pt.x[8], 172);
            assert_eq!(regs.pt.x[0], restartblock);
            assert_eq!(regs.orig_x0, restartblock);

            regs.prepare_syscall_restart();
            assert_eq!(regs.pt.pc, code_addr);
            assert_eq!(regs.pt.x[0], restartblock);
            assert_eq!(regs.pt.x[8], 172);

            assert_eq!(platform.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
            assert_eq!(regs.pt.pc, code_addr + 4);
            assert_eq!(
                regs.pt.x[8], 172,
                "x8 must remain 172 (NOT clobbered to SYS_RESTART_SYSCALL=128)"
            );
            assert_eq!(regs.pt.x[0], restartblock);
            assert_eq!(regs.pt.x[7], 0x9999_AAAA_BBBB_CCCC);
        }

        platform.destroy_vcpu(vcpu).unwrap();
        platform.destroy_address_space(space).unwrap();
        host.release_region(code.id).unwrap();
    }

    #[test]
    fn arm64_ptrace_multi_vcpu_concurrent_and_protect_unmap_visibility() {
        let host = LinuxHost::new();
        let platform = PtracePlatform::new().expect("PtracePlatform::new");
        let space = platform.new_address_space().expect("space");

        let vcpu1 = platform
            .new_vcpu(&VcpuConfig {
                id: VcpuId(110),
                cpu_features: Default::default(),
            })
            .expect("vcpu1");
        let vcpu2 = platform
            .new_vcpu(&VcpuConfig {
                id: VcpuId(111),
                cpu_features: Default::default(),
            })
            .expect("vcpu2");

        let code_addr = 0x0000_0000_0102_0000u64;
        let data_addr = 0x0000_0000_0103_0000u64;
        let obs_addr = 0x0000_0000_0103_4000u64;

        // Offset 0: `str x1, [x0]; b #-4`              (tight store loop into `[data_addr]`)
        // Offset 8: `ldr x1, [x0]; str x1, [x2]; b #-8` (load `[data_addr]`, publish to `[obs_addr]`)
        let code = map_code(
            &host,
            &platform,
            space,
            code_addr,
            &[
                INSN_STR_X1_X0,
                INSN_B_BACK1,
                INSN_LDR_X1_X0,
                INSN_STR_X1_X2,
                INSN_B_BACK2,
            ],
        );

        let data = host.alloc_backing(4096).expect("alloc data");
        let obs = host.alloc_backing(4096).expect("alloc obs");
        platform
            .map(
                space,
                GuestRange::new(data_addr, 4096),
                MapSource::Extents(ExtentRun {
                    region: data.id,
                    offset: 0,
                    len: 4096,
                }),
                Prot::READ.union(Prot::WRITE),
            )
            .expect("map data RW");
        platform
            .map(
                space,
                GuestRange::new(obs_addr, 4096),
                MapSource::Extents(ExtentRun {
                    region: obs.id,
                    offset: 0,
                    len: 4096,
                }),
                Prot::READ.union(Prot::WRITE),
            )
            .expect("map obs RW");

        let mut regs1 = Regs::default();
        regs1.pt.pc = code_addr;
        regs1.pt.x[0] = data_addr;
        regs1.pt.x[1] = 0xBEEF_CAFE;

        let mut regs2 = Regs::default();
        regs2.pt.pc = code_addr + 8;
        regs2.pt.x[0] = data_addr;
        regs2.pt.x[2] = obs_addr;

        // Run vcpu1 (writer) and vcpu2 (reader) CONCURRENTLY in the same AddressSpace.
        // Wait until BOTH vcpu1 has written `data_addr` AND vcpu2 has observed it via
        // `obs_addr`; then downgrade `data_addr` to READ -> vcpu1 MUST fault while
        // vcpu2 keeps reading; then unmap `data_addr` -> vcpu2 MUST fault!
        thread::scope(|s| {
            let t1 = s.spawn(|| platform.run(vcpu1, space, &mut regs1));
            let t2 = s.spawn(|| platform.run(vcpu2, space, &mut regs2));

            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                // SAFETY: `obs.base` is mapped RW in the warden and written by vcpu2
                // only after reading `data_addr` written by vcpu1.
                let val = unsafe { (obs.base as *const u64).read_volatile() };
                if val == 0xBEEF_CAFE {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "vcpu2 did not observe vcpu1's write in shared memory"
                );
                thread::sleep(Duration::from_millis(1));
            }

            // Downgrade to READ-only: vcpu1 (writer) must fault immediately.
            platform
                .protect(space, GuestRange::new(data_addr, 4096), Prot::READ)
                .expect("protect READ");
            let e1 = t1.join().expect("t1 join").expect("vcpu1 run");
            assert_eq!(
                e1,
                Exit::Fault {
                    addr: data_addr,
                    access: Access::UNKNOWN,
                }
            );

            // Now unmap: vcpu2 (reader) must fault immediately.
            platform
                .unmap(space, GuestRange::new(data_addr, 4096))
                .expect("unmap");
            let e2 = t2.join().expect("t2 join").expect("vcpu2 run");
            assert_eq!(
                e2,
                Exit::Fault {
                    addr: data_addr,
                    access: Access::UNKNOWN,
                }
            );
        });
        assert_eq!(regs2.pt.x[1], 0xBEEF_CAFE);

        platform.destroy_vcpu(vcpu1).unwrap();
        platform.destroy_vcpu(vcpu2).unwrap();
        platform.destroy_address_space(space).unwrap();
        host.release_region(obs.id).unwrap();
        host.release_region(data.id).unwrap();
        host.release_region(code.id).unwrap();
    }

    #[test]
    fn arm64_ptrace_vcpu_moves_across_threads_kicks_reuses_and_reaps_cleanly() {
        let host = LinuxHost::new();
        let platform = PtracePlatform::new().expect("PtracePlatform::new");
        let space = platform.new_address_space().expect("space");
        let stub_pid = platform.stub_pid(space).expect("stub_pid");

        let vcpu = platform
            .new_vcpu(&VcpuConfig {
                id: VcpuId(120),
                cpu_features: Default::default(),
            })
            .expect("vcpu");

        let code_addr = 0x0000_0000_0104_0000u64;
        // Offset 0: `add x0, x0, #1; b #-4` (incrementing spin loop)
        // Offset 8: `svc #0`
        let code = map_code(
            &host,
            &platform,
            space,
            code_addr,
            &[INSN_ADD_X0_1, INSN_B_BACK1, INSN_SVC0],
        );

        // 1. Pre-kick before `run()` starts: must return `Exit::Kicked` immediately.
        platform.kick(vcpu).expect("pre-kick");
        let mut regs = Regs::default();
        regs.pt.pc = code_addr + 8;
        assert_eq!(platform.run(vcpu, space, &mut regs), Ok(Exit::Kicked));
        assert_eq!(regs.pt.pc, code_addr + 8);

        // 2. Drive `vcpu` from a scoped worker thread (which exits after scope!),
        //    kick it from the main thread, then verify it keeps working on main thread.
        //    Under heavy parallel test load on 4-vCPU CI hosts, 10 ms may fire before the
        //    worker thread finishes entering the guest loop; retry with increasing delays.
        regs.pt.pc = code_addr;
        regs.pt.x[0] = 0;

        for delay_ms in [20u64, 50, 100, 200, 400] {
            thread::scope(|s| {
                let worker = s.spawn(|| platform.run(vcpu, space, &mut regs));
                thread::sleep(Duration::from_millis(delay_ms));
                platform.kick(vcpu).expect("kick worker");
                let res = worker.join().expect("worker join").expect("worker run");
                assert_eq!(res, Exit::Kicked);
            });
            if regs.pt.x[0] > 0 {
                break;
            }
        }
        assert!(
            regs.pt.x[0] > 0,
            "guest loop must have made progress before kick"
        );

        // 3. Reuse the exact same `vcpu` back on the main thread AFTER the scoped
        //    worker OS thread has already exited! (Proves no PTRACE_O_EXITKILL death.)
        regs.pt.pc = code_addr + 8;
        regs.pt.x[8] = 172;
        regs.pt.x[7] = 0x4242_4242;
        assert_eq!(platform.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        assert_eq!(regs.pt.pc, code_addr + 12);
        assert_eq!(regs.pt.x[7], 0x4242_4242);

        // 4. Destroy `vcpu` and `space` and verify `/proc/<stub_pid>` is gone.
        platform.destroy_vcpu(vcpu).expect("destroy_vcpu");
        platform
            .destroy_address_space(space)
            .expect("destroy_address_space");
        assert!(
            !Path::new(&format!("/proc/{stub_pid}")).exists(),
            "/proc/{stub_pid} must disappear immediately after destroy"
        );

        host.release_region(code.id).unwrap();
    }

    #[test]
    fn arm64_ptrace_kick_latches_before_run_and_across_races() {
        use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

        let host = LinuxHost::new();
        let platform = PtracePlatform::new().expect("PtracePlatform::new");
        let space = platform.new_address_space().expect("space");

        let vcpu = platform
            .new_vcpu(&VcpuConfig {
                id: VcpuId(125),
                cpu_features: Default::default(),
            })
            .expect("vcpu");

        let code_addr = 0x0000_0000_0104_8000u64;
        // `svc #0; b #-4`
        let code = map_code(
            &host,
            &platform,
            space,
            code_addr,
            &[INSN_SVC0, INSN_B_BACK1],
        );

        let mut regs = Regs::default();
        regs.pt.pc = code_addr;
        regs.pt.x[8] = 172;
        regs.pt.x[7] = 0x1357_2468;

        // 1. Multiple pre-run kicks coalesce into one latched Exit::Kicked on the next run.
        platform.kick(vcpu).expect("pre-kick 1");
        platform.kick(vcpu).expect("pre-kick 2");
        assert_eq!(platform.run(vcpu, space, &mut regs), Ok(Exit::Kicked));
        assert_eq!(regs.pt.pc, code_addr);

        // 2. Subsequent run executes normally (latch was cleared after consumption).
        assert_eq!(platform.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        assert_eq!(regs.pt.pc, code_addr + 4);
        assert_eq!(regs.pt.x[7], 0x1357_2468);

        // 3. Concurrent kick storm while guest runs syscalls: verify zero hangs,
        //    zero corrupted x7, and zero stale signals left behind.
        let stop = AtomicBool::new(false);
        let mut kicked_count = 0usize;
        let mut syscall_count = 0usize;

        thread::scope(|s| {
            let kicker = s.spawn(|| {
                while !stop.load(AtomicOrdering::Relaxed) {
                    platform.kick(vcpu).expect("storm kick");
                    thread::yield_now();
                }
            });

            for _ in 0..200 {
                regs.pt.pc = code_addr;
                regs.pt.x[7] = 0xDEAD_BEEF_1234_5678;
                match platform.run(vcpu, space, &mut regs).expect("storm run") {
                    Exit::Kicked => kicked_count += 1,
                    Exit::Syscall => {
                        assert_eq!(regs.pt.x[7], 0xDEAD_BEEF_1234_5678);
                        syscall_count += 1;
                    }
                    other => panic!("unexpected exit during kick storm: {other:?}"),
                }
            }

            stop.store(true, AtomicOrdering::Relaxed);
            kicker.join().expect("kicker joined");
        });

        assert!(
            kicked_count > 0,
            "expected at least one Exit::Kicked during storm (syscalls={syscall_count})"
        );

        // Consume at most one final latched kick from the tail of the storm,
        // then verify clean un-kicked syscall execution with zero stale signals.
        regs.pt.pc = code_addr;
        regs.pt.x[7] = 0xABCD_EF01;
        if platform.run(vcpu, space, &mut regs).expect("post-storm 1") == Exit::Kicked {
            regs.pt.pc = code_addr;
            assert_eq!(platform.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        }
        assert_eq!(regs.pt.x[7], 0xABCD_EF01);

        platform.destroy_vcpu(vcpu).unwrap();
        platform.destroy_address_space(space).unwrap();
        host.release_region(code.id).unwrap();
    }

    #[test]
    fn arm64_ptrace_maps_readonly_source_private_without_mutating_file() {
        let host = LinuxHost::new();
        let platform = PtracePlatform::new().expect("PtracePlatform::new");
        let space = platform.new_address_space().expect("space");
        let vcpu = platform
            .new_vcpu(&VcpuConfig {
                id: VcpuId(130),
                cpu_features: Default::default(),
            })
            .expect("vcpu");

        let tmp = TempDir::new("ptrace-ro-src");
        let file_path = tmp.path().join("ro.bin");
        let mut file_bytes = vec![0u8; 4096];
        file_bytes[0..8].copy_from_slice(&0x1122_3344_5566_7788u64.to_le_bytes());
        fs::write(&file_path, &file_bytes).expect("write ro file");

        let source_id = host
            .register_readonly_path(&file_path)
            .expect("register ro");

        let code_addr = 0x0000_0000_0105_0000u64;
        let ro_addr = 0x0000_0000_0106_0000u64;

        let code = map_code(
            &host,
            &platform,
            space,
            code_addr,
            &[INSN_LDR_X1_X0, INSN_STR_X1_X0, INSN_SVC0],
        );

        // Map the registered read-only source via RegionId(source_id) as RW (MAP_PRIVATE):
        // guest reads initial file bytes and writes privately without modifying the file!
        platform
            .map(
                space,
                GuestRange::new(ro_addr, 4096),
                MapSource::Extents(ExtentRun {
                    region: RegionId(source_id),
                    offset: 0,
                    len: 4096,
                }),
                Prot::READ.union(Prot::WRITE),
            )
            .expect("map readonly source via RegionId");

        let mut regs = Regs::default();
        regs.pt.pc = code_addr;
        regs.pt.x[0] = ro_addr;
        assert_eq!(platform.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        assert_eq!(regs.pt.x[1], 0x1122_3344_5566_7788);

        // Overwrite privately with a new value, then verify on-disk file is untouched.
        regs.pt.pc = code_addr + 4; // `str x1, [x0]; svc #0`
        regs.pt.x[1] = 0x9999_8888_7777_6666;
        assert_eq!(platform.run(vcpu, space, &mut regs), Ok(Exit::Syscall));

        let on_disk = fs::read(&file_path).expect("re-read ro file");
        assert_eq!(
            u64::from_le_bytes(on_disk[0..8].try_into().unwrap()),
            0x1122_3344_5566_7788,
            "registered readonly source file must NEVER be modified by guest writes"
        );

        platform.destroy_vcpu(vcpu).unwrap();
        platform.destroy_address_space(space).unwrap();
        host.release_region(code.id).unwrap();
        host.unregister_source(source_id).unwrap();
    }

    #[test]
    fn arm64_ptrace_stub_address_space_is_strictly_rule_h2_clean() {
        let platform = PtracePlatform::new().expect("PtracePlatform::new");
        let space = platform.new_address_space().expect("space");
        let stub_pid = platform.stub_pid(space).expect("stub_pid");

        let maps = fs::read_to_string(format!("/proc/{stub_pid}/maps"))
            .expect("read /proc/<stub_pid>/maps");
        let mut count = 0usize;
        for line in maps.lines() {
            let Some(range) = line.split_whitespace().next() else {
                continue;
            };
            let (lo_s, hi_s) = range.split_once('-').expect("range format");
            let lo = u64::from_str_radix(lo_s, 16).unwrap();
            let hi = u64::from_str_radix(hi_s, 16).unwrap();
            assert!(
                ARM64_LAYOUT.stub_reserved.contains_range(lo, hi - lo),
                "unexpected mapping outside ARM64_LAYOUT.stub_reserved: {line}"
            );
            assert!(
                lo >= ARM64_LAYOUT.guest_max_addr,
                "guest VA space [0, guest_max_addr) must be 100% empty before mapping: {line}"
            );
            count += 1;
        }
        assert_eq!(
            count, 1,
            "stub should have exactly 1 mapping (the RX stub code page), got:\n{maps}"
        );

        platform.destroy_address_space(space).unwrap();
    }

    #[test]
    #[ignore = "benchmark: measure arm64 ptrace and LinuxHost latency/throughput"]
    fn bench_arm64_ptrace_and_linux_host_metrics() {
        let host = LinuxHost::new();
        let platform = PtracePlatform::new().expect("PtracePlatform::new");
        let space = platform.new_address_space().expect("space");
        let vcpu = platform
            .new_vcpu(&VcpuConfig {
                id: VcpuId(900),
                cpu_features: Default::default(),
            })
            .expect("vcpu");

        let code_addr = 0x0000_0000_0200_0000u64;
        let data_addr = 0x0000_0000_0201_0000u64;
        // Offset 0: `svc #0; b #-4`
        // Offset 8: `b .`
        let code = map_code(
            &host,
            &platform,
            space,
            code_addr,
            &[INSN_SVC0, INSN_B_BACK1, INSN_B_SELF],
        );

        let mut regs = Regs::default();
        regs.pt.pc = code_addr;
        regs.pt.x[8] = 172;
        regs.pt.x[7] = 0x7777;

        // Warm up runner thread & stub caches.
        for _ in 0..50 {
            regs.pt.pc = code_addr;
            assert_eq!(platform.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        }

        // 1. Syscall round-trip WITH x7 workaround + unconditional NT_ARM_SYSTEM_CALL=-1 (production).
        let syscall_iters = 2_000usize;
        let mut samples_with = Vec::with_capacity(syscall_iters);
        for _ in 0..syscall_iters {
            regs.pt.pc = code_addr;
            let t0 = Instant::now();
            let exit = platform.run(vcpu, space, &mut regs).expect("run");
            samples_with.push(t0.elapsed().as_nanos() as u64);
            debug_assert_eq!(exit, Exit::Syscall);
        }

        // 2. Syscall round-trip WITH x7 workaround + conditional NT_ARM_SYSTEM_CALL=-1 (pre-read NT_PRSTATUS).
        let mut samples_cond = Vec::with_capacity(syscall_iters);
        for _ in 0..syscall_iters {
            regs.pt.pc = code_addr;
            let t0 = Instant::now();
            let exit = platform
                .run_with_conditional_syscallno_clear_for_bench(vcpu, space, &mut regs)
                .expect("run conditional");
            samples_cond.push(t0.elapsed().as_nanos() as u64);
            debug_assert_eq!(exit, Exit::Syscall);
        }

        // 3. Syscall round-trip WITHOUT x7 workaround (raw PTRACE_SYSEMU baseline).
        let mut samples_without = Vec::with_capacity(syscall_iters);
        for _ in 0..syscall_iters {
            regs.pt.pc = code_addr;
            let t0 = Instant::now();
            let exit = platform
                .run_without_x7_workaround_for_bench(vcpu, space, &mut regs)
                .expect("run without x7");
            samples_without.push(t0.elapsed().as_nanos() as u64);
            debug_assert_eq!(exit, Exit::Syscall);
        }

        // 3. Platform::map, protect, unmap latencies.
        let data = host.alloc_backing(4096).expect("alloc data");
        let extent = MapSource::Extents(ExtentRun {
            region: data.id,
            offset: 0,
            len: 4096,
        });
        let map_iters = 500usize;
        let mut map_ns = Vec::with_capacity(map_iters);
        let mut prot_ns = Vec::with_capacity(map_iters);
        let mut unmap_ns = Vec::with_capacity(map_iters);
        for _ in 0..map_iters {
            let t0 = Instant::now();
            platform
                .map(
                    space,
                    GuestRange::new(data_addr, 4096),
                    extent,
                    Prot::READ.union(Prot::WRITE),
                )
                .expect("map");
            map_ns.push(t0.elapsed().as_nanos() as u64);

            let t1 = Instant::now();
            platform
                .protect(space, GuestRange::new(data_addr, 4096), Prot::READ)
                .expect("protect");
            prot_ns.push(t1.elapsed().as_nanos() as u64);

            let t2 = Instant::now();
            platform
                .unmap(space, GuestRange::new(data_addr, 4096))
                .expect("unmap");
            unmap_ns.push(t2.elapsed().as_nanos() as u64);
        }

        // 4. Cross-thread Platform::kick wake latency.
        let kick_iters = 50usize;
        let mut kick_ns = Vec::with_capacity(kick_iters);
        for _ in 0..kick_iters {
            let mut spin_regs = Regs::default();
            spin_regs.pt.pc = code_addr + 8; // `b .`
            let elapsed = thread::scope(|s| {
                let h = s.spawn(|| platform.run(vcpu, space, &mut spin_regs));
                thread::sleep(Duration::from_millis(1));
                let t0 = Instant::now();
                platform.kick(vcpu).expect("kick");
                let exit = h.join().expect("join").expect("run");
                let dt = t0.elapsed().as_nanos() as u64;
                assert_eq!(exit, Exit::Kicked);
                dt
            });
            kick_ns.push(elapsed);
        }

        // 5. LinuxHost::dirty_pages throughput over a 16 MiB private file mapping.
        let tmp = TempDir::new("bench-pagemap");
        let file_path = tmp.path().join("16m.bin");
        let file_size = 16 * 1024 * 1024;
        fs::write(&file_path, vec![0x5Au8; file_size]).expect("write 16 MiB");
        let src_id = host
            .register_readonly_path(&file_path)
            .expect("register 16M");
        let priv_reg = host
            .map_readonly_private(src_id, 0, file_size)
            .expect("map 16M private");
        // Dirty every 16th page (256 dirty pages out of 4096).
        let num_pages = file_size / 4096;
        for p in (0..num_pages).step_by(16) {
            unsafe { *((priv_reg.base as *mut u8).add(p * 4096)) = 0xAA };
        }
        let mut bm = vec![0u64; num_pages.div_ceil(64)];
        let dirty_iters = 100usize;
        let t_pm = Instant::now();
        let mut last_dirty = 0usize;
        for _ in 0..dirty_iters {
            last_dirty = host
                .dirty_pages(priv_reg.id, 0, num_pages, &mut bm)
                .expect("dirty_pages");
        }
        let pm_total_ns = t_pm.elapsed().as_nanos() as f64;
        let pm_per_scan_us = (pm_total_ns / dirty_iters as f64) / 1_000.0;
        let pm_mib_per_s = (16.0 * dirty_iters as f64) / (pm_total_ns / 1e9);

        fn stats(mut v: Vec<u64>) -> (f64, f64, f64) {
            v.sort_unstable();
            let avg = (v.iter().sum::<u64>() as f64 / v.len() as f64) / 1_000.0;
            let p50 = v[v.len() / 2] as f64 / 1_000.0;
            let p95 = v[(v.len() * 95) / 100] as f64 / 1_000.0;
            (avg, p50, p95)
        }

        let (w_avg, w_p50, w_p95) = stats(samples_with);
        let (c_avg, c_p50, c_p95) = stats(samples_cond);
        let (wo_avg, wo_p50, wo_p95) = stats(samples_without);
        let (m_avg, m_p50, m_p95) = stats(map_ns);
        let (p_avg, p_p50, p_p95) = stats(prot_ns);
        let (u_avg, u_p50, u_p95) = stats(unmap_ns);
        let (k_avg, k_p50, k_p95) = stats(kick_ns);

        println!("=== R3 arm64 Linux PtracePlatform & LinuxHost Benchmarks ===");
        println!(
            "svc #0 round-trip (WITH x7 + uncond NT_ARM_SYSTEM_CALL=-1, n={syscall_iters}): avg={w_avg:.2} us, p50={w_p50:.2} us, p95={w_p95:.2} us"
        );
        println!(
            "svc #0 round-trip (WITH x7 + cond   NT_ARM_SYSTEM_CALL=-1, n={syscall_iters}): avg={c_avg:.2} us, p50={c_p50:.2} us, p95={c_p95:.2} us"
        );
        println!(
            "svc #0 round-trip (WITHOUT x7 workaround, n={syscall_iters}):                  avg={wo_avg:.2} us, p50={wo_p50:.2} us, p95={wo_p95:.2} us"
        );
        println!(
            "x7 + NT_ARM_SYSTEM_CALL workaround delta:                                avg={:.2} us, p50={:.2} us",
            w_avg - wo_avg,
            w_p50 - wo_p50
        );
        println!(
            "unconditional vs conditional NT_ARM_SYSTEM_CALL delta (uncond - cond):   avg={:.2} us, p50={:.2} us",
            w_avg - c_avg,
            w_p50 - c_p50
        );
        println!(
            "Platform::map     (4 KiB, n={map_iters}):                     avg={m_avg:.2} us, p50={m_p50:.2} us, p95={m_p95:.2} us"
        );
        println!(
            "Platform::protect (4 KiB, n={map_iters}):                     avg={p_avg:.2} us, p50={p_p50:.2} us, p95={p_p95:.2} us"
        );
        println!(
            "Platform::unmap   (4 KiB, n={map_iters}):                     avg={u_avg:.2} us, p50={u_p50:.2} us, p95={u_p95:.2} us"
        );
        println!(
            "Platform::kick    (cross-thread, n={kick_iters}):              avg={k_avg:.2} us, p50={k_p50:.2} us, p95={k_p95:.2} us"
        );
        println!(
            "LinuxHost::dirty_pages (16 MiB / {num_pages} pages, {last_dirty} dirty, n={dirty_iters}): avg={pm_per_scan_us:.2} us/scan ({pm_mib_per_s:.1} MiB/s)"
        );

        platform.destroy_vcpu(vcpu).unwrap();
        platform.destroy_address_space(space).unwrap();
        host.release_region(priv_reg.id).unwrap();
        host.unregister_source(src_id).unwrap();
        host.release_region(data.id).unwrap();
        host.release_region(code.id).unwrap();
    }

    #[test]
    fn arm64_ptrace_lazy_fp_preserves_state_across_vcpu_switch_space_move_and_destroy() {
        use rvisor_kernel_arch::arm64::FpState;

        const INSN_FMOV_D0_X0: u32 = 0x9E67_0000;
        const INSN_INS_V0_D1_X1: u32 = 0x4E18_1C20;
        const INSN_FMOV_X2_D0: u32 = 0x9E66_0002;
        const INSN_UMOV_X3_V0_D1: u32 = 0x4E18_3C03;

        let host = LinuxHost::new();
        let platform = PtracePlatform::new().expect("PtracePlatform::new");
        let space1 = platform.new_address_space().expect("space1");
        let space2 = platform.new_address_space().expect("space2");
        let vcpu1 = platform
            .new_vcpu(&VcpuConfig {
                id: VcpuId(201),
                cpu_features: Default::default(),
            })
            .expect("vcpu1");
        let vcpu2 = platform
            .new_vcpu(&VcpuConfig {
                id: VcpuId(202),
                cpu_features: Default::default(),
            })
            .expect("vcpu2");

        // Program:
        //   +0x00: fmov d0, x0; ins v0.d[1], x1; svc #0   (write v0)
        //   +0x0c: fmov x2, d0; umov x3, v0.d[1]; svc #0  (read v0)
        let code_addr = 0x0000_0000_0107_0000u64;
        let program = [
            INSN_FMOV_D0_X0,
            INSN_INS_V0_D1_X1,
            INSN_SVC0,
            INSN_FMOV_X2_D0,
            INSN_UMOV_X3_V0_D1,
            INSN_SVC0,
        ];
        let code1 = map_code(&host, &platform, space1, code_addr, &program);
        let code2 = map_code(&host, &platform, space2, code_addr, &program);

        // 1. Steady-state same-vCPU fast path keeps v0 live in exec_tid across runs.
        let mut regs1 = Regs::default();
        regs1.pt.pc = code_addr;
        regs1.pt.x[0] = 0x0123_4567_89AB_CDEF;
        regs1.pt.x[1] = 0xFEDC_BA98_7654_3210;
        assert_eq!(platform.run(vcpu1, space1, &mut regs1), Ok(Exit::Syscall));
        assert_eq!(platform.run(vcpu1, space1, &mut regs1), Ok(Exit::Syscall));
        assert_eq!(regs1.pt.x[2], 0x0123_4567_89AB_CDEF);
        assert_eq!(regs1.pt.x[3], 0xFEDC_BA98_7654_3210);

        // Lazy get_fp_state pulls live v0 from exec_tid.
        let mut raw = [0u8; FpState::SIZE];
        platform.get_fp_state(vcpu1, &mut raw).expect("get_fp 1");
        let fp1 = FpState::from_le_bytes(&raw);
        assert_eq!(fp1.vregs[0], [0x0123_4567_89AB_CDEF, 0xFEDC_BA98_7654_3210]);

        // 2. set_fp_state invalidates the lazy cache so next run loads the new FP state.
        let mut injected = FpState::default();
        injected.vregs[0] = [0x1111_2222_3333_4444, 0x5555_6666_7777_8888];
        platform
            .set_fp_state(vcpu1, &injected.to_le_bytes())
            .expect("set_fp 1");
        regs1.pt.pc = code_addr + 12;
        assert_eq!(platform.run(vcpu1, space1, &mut regs1), Ok(Exit::Syscall));
        assert_eq!(regs1.pt.x[2], 0x1111_2222_3333_4444);
        assert_eq!(regs1.pt.x[3], 0x5555_6666_7777_8888);

        // 3. vcpu2 running sequentially on space1 evicts vcpu1's live FP from the single runner,
        //    preserving both vCPUs' distinct guest-written v0 registers.
        regs1.pt.pc = code_addr;
        regs1.pt.x[0] = 0xAAAA_0000_0000_0001;
        regs1.pt.x[1] = 0xAAAA_0000_0000_0002;
        assert_eq!(platform.run(vcpu1, space1, &mut regs1), Ok(Exit::Syscall));

        let mut regs2 = Regs::default();
        regs2.pt.pc = code_addr;
        regs2.pt.x[0] = 0xBBBB_0000_0000_0003;
        regs2.pt.x[1] = 0xBBBB_0000_0000_0004;
        assert_eq!(platform.run(vcpu2, space1, &mut regs2), Ok(Exit::Syscall));

        // Resume vcpu1 on space1 -> reloads evicted v0; verify vcpu2's v0 via get_fp_state too.
        regs1.pt.pc = code_addr + 12;
        assert_eq!(platform.run(vcpu1, space1, &mut regs1), Ok(Exit::Syscall));
        assert_eq!(regs1.pt.x[2], 0xAAAA_0000_0000_0001);
        assert_eq!(regs1.pt.x[3], 0xAAAA_0000_0000_0002);

        platform.get_fp_state(vcpu2, &mut raw).expect("get_fp 2");
        assert_eq!(
            FpState::from_le_bytes(&raw).vregs[0],
            [0xBBBB_0000_0000_0003, 0xBBBB_0000_0000_0004]
        );

        // 4. Moving vcpu1 to space2 without calling get_fp_state pulls live v0 from space1's runner.
        regs1.pt.pc = code_addr;
        regs1.pt.x[0] = 0xCCCC_1111_2222_3333;
        regs1.pt.x[1] = 0xCCCC_4444_5555_6666;
        assert_eq!(platform.run(vcpu1, space1, &mut regs1), Ok(Exit::Syscall));

        regs1.pt.pc = code_addr + 12;
        assert_eq!(platform.run(vcpu1, space2, &mut regs1), Ok(Exit::Syscall));
        assert_eq!(regs1.pt.x[2], 0xCCCC_1111_2222_3333);
        assert_eq!(regs1.pt.x[3], 0xCCCC_4444_5555_6666);

        // 5. Destroying space2 while vcpu1's FP is live flushes v0 before shutting down exec_tid.
        regs1.pt.pc = code_addr;
        regs1.pt.x[0] = 0xDDDD_7777_8888_9999;
        regs1.pt.x[1] = 0xDDDD_AAAA_BBBB_CCCC;
        assert_eq!(platform.run(vcpu1, space2, &mut regs1), Ok(Exit::Syscall));
        platform
            .destroy_address_space(space2)
            .expect("destroy space2");

        platform
            .get_fp_state(vcpu1, &mut raw)
            .expect("get_fp after space destroy");
        assert_eq!(
            FpState::from_le_bytes(&raw).vregs[0],
            [0xDDDD_7777_8888_9999, 0xDDDD_AAAA_BBBB_CCCC]
        );

        platform.destroy_vcpu(vcpu1).unwrap();
        platform.destroy_vcpu(vcpu2).unwrap();
        platform.destroy_address_space(space1).unwrap();
        host.release_region(code1.id).unwrap();
        host.release_region(code2.id).unwrap();
    }

    #[test]
    fn arm64_ptrace_cached_tpidr_el0_tracks_guest_and_warden_updates() {
        const INSN_MRS_X10_TPIDR_EL0: u32 = 0xD53B_D04A;
        const INSN_MSR_TPIDR_EL0_X0: u32 = 0xD51B_D040;

        let host = LinuxHost::new();
        let platform = PtracePlatform::new().expect("PtracePlatform::new");
        let space = platform.new_address_space().expect("space");
        let vcpu = platform
            .new_vcpu(&VcpuConfig {
                id: VcpuId(203),
                cpu_features: Default::default(),
            })
            .expect("vcpu");

        let code_addr = 0x0000_0000_0108_0000u64;
        // +0x00: mrs x10, tpidr_el0; svc #0
        // +0x08: msr tpidr_el0, x0;  svc #0
        let code = map_code(
            &host,
            &platform,
            space,
            code_addr,
            &[
                INSN_MRS_X10_TPIDR_EL0,
                INSN_SVC0,
                INSN_MSR_TPIDR_EL0_X0,
                INSN_SVC0,
            ],
        );

        // 1. Warden sets tpidr_el0; second consecutive run exercises cached-TLS write elision.
        let mut regs = Regs {
            tpidr_el0: 0x1111_2222_3333_4444,
            ..Default::default()
        };
        for _ in 0..2 {
            regs.pt.pc = code_addr;
            regs.pt.x[10] = 0;
            assert_eq!(platform.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
            assert_eq!(regs.pt.x[10], 0x1111_2222_3333_4444);
            assert_eq!(regs.tpidr_el0, 0x1111_2222_3333_4444);
        }

        // 2. Guest modifies tpidr_el0 via unprivileged MSR -> warden observes updated value.
        regs.pt.pc = code_addr + 8;
        regs.pt.x[0] = 0xAAAA_BBBB_CCCC_DDDD;
        assert_eq!(platform.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        assert_eq!(regs.tpidr_el0, 0xAAAA_BBBB_CCCC_DDDD);

        // Next run reads back guest-modified tpidr_el0 (cache stayed coherent with guest MSR).
        regs.pt.pc = code_addr;
        regs.pt.x[10] = 0;
        assert_eq!(platform.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        assert_eq!(regs.pt.x[10], 0xAAAA_BBBB_CCCC_DDDD);

        // 3. Warden overrides tpidr_el0 -> cache detects mismatch and writes NT_ARM_TLS.
        regs.tpidr_el0 = 0x5555_6666_7777_8888;
        regs.pt.pc = code_addr;
        regs.pt.x[10] = 0;
        assert_eq!(platform.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        assert_eq!(regs.pt.x[10], 0x5555_6666_7777_8888);
        assert_eq!(regs.tpidr_el0, 0x5555_6666_7777_8888);

        platform.destroy_vcpu(vcpu).unwrap();
        platform.destroy_address_space(space).unwrap();
        host.release_region(code.id).unwrap();
    }
}
