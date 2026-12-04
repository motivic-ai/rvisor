use std::sync::Arc;
use std::time::Duration;

use rvisor_kernel_arch::x86_64::PAGE_SIZE;
use rvisor_kernel_arch::{Arch, Regs};
use rvisor_kernel_core::{
    Exit, ExtentRun, GuestRange, Host, MapSource, Platform, PlatformError, Prot, VcpuConfig, VcpuId,
};

use crate::host::BackingRegistry;
use crate::sys::{self, SYS_GETPID};

use super::affinity::{
    CpuMask, MAX_CPUS, count_cpus_in_mask, get_affinity_mask, pick_nth_cpu_in_mask,
};
use super::{ESRCH, PtracePlatform};

fn cpu_in_mask(mask: &CpuMask, cpu: u32) -> bool {
    let idx = cpu as usize;
    idx < MAX_CPUS && (mask[idx / 64] & (1u64 << (idx % 64))) != 0
}

#[test]
fn pick_nth_cpu_in_mask_handles_sparse_and_multiword_masks() {
    let empty: CpuMask = [0u64; MAX_CPUS / 64];
    assert_eq!(count_cpus_in_mask(&empty), 0);
    assert_eq!(pick_nth_cpu_in_mask(&empty, 0), None);
    assert_eq!(pick_nth_cpu_in_mask(&empty, 7), None);

    let mut single: CpuMask = [0u64; MAX_CPUS / 64];
    single[0] = 1u64 << 9;
    assert_eq!(count_cpus_in_mask(&single), 1);
    assert_eq!(pick_nth_cpu_in_mask(&single, 0), Some(9));
    assert_eq!(pick_nth_cpu_in_mask(&single, 1), Some(9));
    assert_eq!(pick_nth_cpu_in_mask(&single, 42), Some(9));

    // Sparse multi-word mask with bits 1, 5, 64, and 130 (words 0, 1, 2).
    let mut sparse: CpuMask = [0u64; MAX_CPUS / 64];
    sparse[0] = (1u64 << 1) | (1u64 << 5);
    sparse[1] = 1u64 << 0; // bit 64
    sparse[2] = 1u64 << 2; // bit 130
    assert_eq!(count_cpus_in_mask(&sparse), 4);
    assert_eq!(pick_nth_cpu_in_mask(&sparse, 0), Some(1));
    assert_eq!(pick_nth_cpu_in_mask(&sparse, 1), Some(5));
    assert_eq!(pick_nth_cpu_in_mask(&sparse, 2), Some(64));
    assert_eq!(pick_nth_cpu_in_mask(&sparse, 3), Some(130));
    // Wrap-around when slot >= count.
    assert_eq!(pick_nth_cpu_in_mask(&sparse, 4), Some(1));
    assert_eq!(pick_nth_cpu_in_mask(&sparse, 5), Some(5));
    assert_eq!(pick_nth_cpu_in_mask(&sparse, 6), Some(64));
    assert_eq!(pick_nth_cpu_in_mask(&sparse, 7), Some(130));
    assert_eq!(pick_nth_cpu_in_mask(&sparse, 102), Some(64));
}

#[test]
fn new_vcpu_honors_caller_supplied_id_and_rejects_duplicates() {
    let reg = Arc::new(BackingRegistry::new());
    let plat =
        PtracePlatform::with_registry_and_stub_pool_size(reg, 0).expect("PtracePlatform pool=0");

    // Caller-supplied non-zero ID is preserved verbatim.
    let v7 = plat
        .new_vcpu(&VcpuConfig {
            id: VcpuId(7),
            ..VcpuConfig::default()
        })
        .expect("new_vcpu(7)");
    assert_eq!(v7, VcpuId(7));

    // Duplicate caller-supplied ID is rejected with InvalidArgument.
    assert_eq!(
        plat.new_vcpu(&VcpuConfig {
            id: VcpuId(7),
            ..VcpuConfig::default()
        }),
        Err(PlatformError::InvalidArgument)
    );

    // Auto-allocation (id == 0) advances past caller-supplied IDs without colliding.
    let v_auto = plat
        .new_vcpu(&VcpuConfig::default())
        .expect("new_vcpu(auto)");
    assert_eq!(v_auto, VcpuId(8));

    // Explicit ID below next_vcpu_id still works if free.
    let v3 = plat
        .new_vcpu(&VcpuConfig {
            id: VcpuId(3),
            ..VcpuConfig::default()
        })
        .expect("new_vcpu(3)");
    assert_eq!(v3, VcpuId(3));

    // Destroying an explicit ID frees it for re-creation.
    plat.destroy_vcpu(v7).expect("destroy_vcpu(7)");
    let v7_again = plat
        .new_vcpu(&VcpuConfig {
            id: VcpuId(7),
            ..VcpuConfig::default()
        })
        .expect("recreate vcpu(7)");
    assert_eq!(v7_again, VcpuId(7));

    // Extreme ID u32::MAX does not brick subsequent auto-allocation.
    let v_max = plat
        .new_vcpu(&VcpuConfig {
            id: VcpuId(u32::MAX),
            ..VcpuConfig::default()
        })
        .expect("new_vcpu(u32::MAX)");
    assert_eq!(v_max, VcpuId(u32::MAX));
    let v_auto2 = plat
        .new_vcpu(&VcpuConfig::default())
        .expect("new_vcpu(auto2)");
    assert_eq!(v_auto2, VcpuId(9));

    plat.destroy_vcpu(v_auto2).expect("destroy v_auto2");
    plat.destroy_vcpu(v_max).expect("destroy v_max");
    plat.destroy_vcpu(v7_again).expect("destroy v7_again");
    plat.destroy_vcpu(v3).expect("destroy v3");
    plat.destroy_vcpu(v_auto).expect("destroy v_auto");
}

#[test]
fn tracer_pin_restores_original_mask_on_destroy_vcpu_and_platform_drop() {
    let handle = std::thread::spawn(|| {
        let orig = get_affinity_mask(0).expect("sched_getaffinity(0) must succeed");
        if count_cpus_in_mask(&orig) < 2 {
            // Single-CPU host or pre-pinned taskset: nothing to narrow/restore.
            return;
        }

        let plat = PtracePlatform::new().expect("PtracePlatform::new");
        let space = plat.new_address_space().expect("new_address_space");
        let v1 = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu v1");

        // Invariant A: new_address_space + new_vcpu must NOT mutate caller affinity.
        assert_eq!(
            get_affinity_mask(0).unwrap(),
            orig,
            "new_address_space/new_vcpu must not narrow caller affinity before first run"
        );

        // Test 1: first run pins to 1 CPU in `orig`; destroy_vcpu restores `orig`.
        let mut regs = Regs {
            rip: 0x1000,
            ..Regs::default()
        };
        let exit = plat.run(v1, space, &mut regs).expect("run v1");
        assert!(
            matches!(exit, Exit::Fault { .. }),
            "expected fault, got {exit:?}"
        );

        let pinned = get_affinity_mask(0).unwrap();
        assert_eq!(count_cpus_in_mask(&pinned), 1);
        let pinned_cpu = pick_nth_cpu_in_mask(&pinned, 0).unwrap();
        assert!(cpu_in_mask(&orig, pinned_cpu));

        plat.destroy_vcpu(v1).expect("destroy_vcpu v1");
        assert_eq!(
            get_affinity_mask(0).unwrap(),
            orig,
            "destroy_vcpu must restore original affinity mask"
        );

        // Test 2: two vCPUs on the same thread share one pin; destroying the first
        // keeps the pin active, and dropping PtracePlatform restores `orig`.
        let va = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu va");
        let vb = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu vb");
        assert_eq!(get_affinity_mask(0).unwrap(), orig);

        let mut regs_a = Regs {
            rip: 0x1000,
            ..Regs::default()
        };
        let exit_a = plat.run(va, space, &mut regs_a).expect("run va");
        assert!(matches!(exit_a, Exit::Fault { .. }));
        let pinned_a = get_affinity_mask(0).unwrap();
        assert_eq!(count_cpus_in_mask(&pinned_a), 1);

        let mut regs_b = Regs {
            rip: 0x1000,
            ..Regs::default()
        };
        let exit_b = plat.run(vb, space, &mut regs_b).expect("run vb");
        assert!(matches!(exit_b, Exit::Fault { .. }));
        let pinned_b = get_affinity_mask(0).unwrap();
        assert_eq!(pinned_b, pinned_a);

        plat.destroy_vcpu(va).expect("destroy_vcpu va");
        assert_eq!(
            get_affinity_mask(0).unwrap(),
            pinned_a,
            "mask must remain pinned while second vCPU on same thread is still live"
        );

        // Drop PtracePlatform without calling destroy_vcpu(vb).
        drop(plat);
        assert_eq!(
            get_affinity_mask(0).unwrap(),
            orig,
            "PtracePlatform::drop must restore original affinity mask"
        );
    });
    handle.join().expect("test thread panicked");
}

fn wait_for_pool_size(plat: &PtracePlatform, expected: usize) -> Vec<i32> {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let pids = plat.debug_pooled_stub_pids();
        if pids.len() == expected {
            return pids;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for pool size {expected}, got {} ({pids:?})",
            pids.len()
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn assert_pid_gone(pid: i32) {
    let rc = sys::kill(pid, 0);
    assert_eq!(
        rc,
        Err(ESRCH),
        "expected pooled stub pid {pid} to be reaped (ESRCH), got {rc:?}"
    );
    assert!(
        !std::path::Path::new(&format!("/proc/{pid}")).exists(),
        "expected /proc/{pid} to be absent after reap"
    );
}

#[test]
fn stub_pool_serves_prebooted_space_and_refills() {
    use rvisor_kernel_arch::x86_64::X86_64;

    let reg = Arc::new(BackingRegistry::new());
    let host = crate::host::LinuxHost::with_registry(Arc::clone(&reg));
    let plat = PtracePlatform::with_registry_and_stub_pool_size(Arc::clone(&reg), 2)
        .expect("PtracePlatform::with_registry_and_stub_pool_size");

    let pooled_before = wait_for_pool_size(&plat, 2);
    assert_eq!(pooled_before.len(), 2);

    let space = plat.new_address_space().expect("new_address_space");
    let space_pid = plat.stub_pid(space).expect("stub_pid");
    assert!(
        pooled_before.contains(&space_pid),
        "expected space pid {space_pid} to come from pool {pooled_before:?}"
    );

    let pooled_after = wait_for_pool_size(&plat, 2);
    assert_eq!(pooled_after.len(), 2);
    assert!(
        !pooled_after.contains(&space_pid),
        "taken space pid {space_pid} must not remain in pool {pooled_after:?}"
    );

    // Execute a minimal `mov eax, 39; syscall` guest snippet inside the pooled space.
    let code_va = 0x40_0000u64;
    let stack_top = 0x7eff_ff00_0000u64;
    let region = host
        .alloc_backing(PAGE_SIZE as usize)
        .expect("alloc_backing");
    let code: &[u8] = &[0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05];
    // SAFETY: `region.base` is a fresh writable 4 KiB backing allocation.
    unsafe {
        core::ptr::copy_nonoverlapping(code.as_ptr(), region.base as *mut u8, code.len());
    }
    plat.map(
        space,
        GuestRange::new(code_va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: region.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code page");

    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let mut regs = X86_64::init_user_regs(code_va, stack_top);
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(regs.rax, SYS_GETPID as u64);

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(region.id).expect("release_region");
    drop(plat);
}

#[test]
fn stub_pool_zero_spawns_nothing_and_caps_at_max() {
    let reg = Arc::new(BackingRegistry::new());
    let plat0 = PtracePlatform::with_registry_and_stub_pool_size(Arc::clone(&reg), 0)
        .expect("PtracePlatform pool=0");
    assert!(plat0.stub_pool.is_none());
    assert!(plat0.debug_pooled_stub_pids().is_empty());
    drop(plat0);

    let plat_cap =
        PtracePlatform::with_registry_and_stub_pool_size(reg, 99).expect("PtracePlatform pool=99");
    let pool = plat_cap.stub_pool.as_ref().expect("pool enabled");
    assert_eq!(pool.target(), PtracePlatform::MAX_STUB_POOL_SIZE);
    assert!(plat_cap.debug_pooled_stub_pids().len() <= PtracePlatform::MAX_STUB_POOL_SIZE);
    drop(plat_cap);
}

#[test]
fn stub_pool_drop_reaps_all_pooled_stubs_without_leaks() {
    let reg = Arc::new(BackingRegistry::new());

    // Case 1: drop immediately after pool fills without taking any space.
    let plat1 = PtracePlatform::with_registry_and_stub_pool_size(Arc::clone(&reg), 2)
        .expect("PtracePlatform pool=2 (case 1)");
    let pids1 = wait_for_pool_size(&plat1, 2);
    drop(plat1);
    for pid in pids1 {
        assert_pid_gone(pid);
    }

    // Case 2: take one pooled stub, wait for refill, then drop platform with
    // both an active space and pooled stubs alive.
    let plat2 = PtracePlatform::with_registry_and_stub_pool_size(reg, 2)
        .expect("PtracePlatform pool=2 (case 2)");
    let initial_pids = wait_for_pool_size(&plat2, 2);
    let space = plat2.new_address_space().expect("new_address_space");
    let active_pid = plat2.stub_pid(space).expect("stub_pid");
    let refilled_pids = wait_for_pool_size(&plat2, 2);
    let mut all_pids = initial_pids;
    all_pids.push(active_pid);
    all_pids.extend(refilled_pids);
    all_pids.sort_unstable();
    all_pids.dedup();
    drop(plat2);
    for pid in all_pids {
        assert_pid_gone(pid);
    }
}
