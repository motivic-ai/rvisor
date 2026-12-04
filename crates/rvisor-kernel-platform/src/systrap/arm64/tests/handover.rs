use core::sync::atomic::Ordering;
use std::time::Duration;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::SIGKILL;
use rvisor_kernel_core::{Exit, GuestRange, MapSource, Platform, PlatformError, Prot, VcpuConfig};

use super::super::super::SeccompTrapConfig;
use super::super::super::common::{
    AbiHasher, LIVE_STUB_ARCH_ARM64, LIVE_STUB_EXPORT_VERSION, LIVE_STUB_LIFELINE_SOCKET_PEEK,
    LiveStubSlotV1, raw_atomic,
};
use super::super::abi::{SLOT0_SPAWN_SEQ, STUB_BASE_STEP, STUB_RESERVED_START};
use super::super::handover::{LiveStubExportV1, stub_abi_digest};
use super::super::platform::SeccompTrapPlatform;
use super::super::pool::MAX_DYING_STUBS;
use super::{
    ARM64_GETPID_INSNS, assert_echild_after_drop, assert_no_zombies_or_orphans_while_alive,
    assert_pid_fully_reaped, children_of_pid, run_in_subreaper_child, wait_for_pool_ready,
    wait_proc_gone, waitpid_any_nowait_all, zombie_children_of_self,
};
use crate::sys;

#[test]
fn sha256_matches_nist_vector_and_live_stub_export_roundtrips() {
    // FIPS 180-4 SHA-256("abc")
    let mut h = AbiHasher::new();
    h.update(b"abc");
    let digest = h.finalize();
    assert_eq!(
        digest,
        [
            0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae,
            0x22, 0x23, 0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c, 0xb4, 0x10, 0xff, 0x61,
            0xf2, 0x00, 0x15, 0xad,
        ]
    );

    let export = LiveStubExportV1 {
        version: LIVE_STUB_EXPORT_VERSION,
        arch: LIVE_STUB_ARCH_ARM64,
        stub_abi_digest: stub_abi_digest(),
        old_space_id: 42,
        stub_pid: 12345,
        stub_base: STUB_RESERVED_START + STUB_BASE_STEP,
        mm_seq: 7,
        spawn_seq: 2,
        lifeline_mode: LIVE_STUB_LIFELINE_SOCKET_PEEK,
        pidfd_idx: 0,
        parent_sock_idx: 1,
        ro_fd_idx: 2,
        shm_fd_idx: 3,
        reply_fd_idx: 4,
        notif_fd_idx: 5,
        slots: vec![
            LiveStubSlotV1 {
                index: 0,
                tid: 12346,
            },
            LiveStubSlotV1 {
                index: 1,
                tid: 12347,
            },
        ],
    };
    let bytes = export.to_bytes();
    let decoded = LiveStubExportV1::from_bytes(&bytes).expect("roundtrip decode");
    assert_eq!(decoded, export);

    // Corrupt magic and truncated payload must fail cleanly.
    let mut bad_magic = bytes.clone();
    bad_magic[0] ^= 1;
    assert_eq!(
        LiveStubExportV1::from_bytes(&bad_magic),
        Err(PlatformError::InvalidArgument)
    );
    assert_eq!(
        LiveStubExportV1::from_bytes(&bytes[..bytes.len() - 1]),
        Err(PlatformError::InvalidArgument)
    );

    // Empty slots and `spawn_seq == 0` must be rejected by `from_bytes`.
    let mut empty_slots = export.clone();
    empty_slots.slots.clear();
    assert_eq!(
        LiveStubExportV1::from_bytes(&empty_slots.to_bytes()),
        Err(PlatformError::InvalidArgument)
    );
    let mut zero_spawn_seq = export;
    zero_spawn_seq.spawn_seq = 0;
    assert_eq!(
        LiveStubExportV1::from_bytes(&zero_spawn_seq.to_bytes()),
        Err(PlatformError::InvalidArgument)
    );
}

#[test]
fn slot_reap_fast_destroy_many_cycles_zero_orphans() {
    use crate::host::LinuxHost;
    use rvisor_kernel_arch::Arch;
    use rvisor_kernel_arch::arm64::{Arm64, PAGE_SIZE};
    use rvisor_kernel_core::{ExtentRun, Host};

    run_in_subreaper_child(
        "systrap::arm64::tests::handover::slot_reap_fast_destroy_many_cycles_zero_orphans",
        "RVISOR_SYSTRAP_ARM64_SLOT_REAP_T1",
        Duration::from_secs(120),
        || {
            const CODE_VA: u64 = 0x0040_0000;
            const SYS_GETPID: u64 = 172;
            const CYCLES: usize = MAX_DYING_STUBS * 4;

            let host = LinuxHost::new();
            let code_reg = host.alloc_backing(PAGE_SIZE as usize).expect("code");
            // SAFETY: `code_reg.base` is a fresh writable page of `PAGE_SIZE` bytes.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    ARM64_GETPID_INSNS.as_ptr(),
                    code_reg.base as *mut u8,
                    ARM64_GETPID_INSNS.len(),
                );
            }

            let plat = SeccompTrapPlatform::new().expect("platform");
            for i in 0..CYCLES {
                let space = plat.new_address_space().expect("space");
                plat.map(
                    space,
                    GuestRange::new(CODE_VA, PAGE_SIZE),
                    MapSource::Extents(ExtentRun {
                        region: code_reg.id,
                        offset: 0,
                        len: PAGE_SIZE,
                    }),
                    Prot::READ.union(Prot::EXEC),
                )
                .expect("map code");
                let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu");
                let mut regs = Arm64::init_user_regs(CODE_VA, 0x7eff_ff00_0000);
                regs.pt.x[0] = i as u64;
                assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
                assert_eq!(regs.pt.x[8], SYS_GETPID);
                assert_eq!(regs.pt.x[0], i as u64);
                plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
                plat.destroy_address_space(space).expect("destroy_space");

                // Only stubs still held in `DyingStubs` may be zombies of this process;
                // auto-reaped slots are never reparented here.
                let z = zombie_children_of_self();
                assert!(
                    z.len() <= MAX_DYING_STUBS + 1,
                    "unbounded zombie growth at cycle {i}: {} zombies ({z:?})",
                    z.len()
                );
            }
            assert_eq!(
                plat.destroy_fast_count.load(Ordering::Relaxed),
                CYCLES as u64,
                "all cycles should use the fast path"
            );
            assert_no_zombies_or_orphans_while_alive(&plat, Duration::from_secs(10));
            drop(plat);
            assert_echild_after_drop();
            host.release_region(code_reg.id).expect("release");
        },
    );
}

#[test]
fn slot_reap_multi_vcpu_fast_destroy_zero_orphans() {
    use crate::host::LinuxHost;
    use rvisor_kernel_arch::Arch;
    use rvisor_kernel_arch::arm64::{Arm64, PAGE_SIZE};
    use rvisor_kernel_core::{ExtentRun, Host};

    run_in_subreaper_child(
        "systrap::arm64::tests::handover::slot_reap_multi_vcpu_fast_destroy_zero_orphans",
        "RVISOR_SYSTRAP_ARM64_SLOT_REAP_T2",
        Duration::from_secs(120),
        || {
            const CODE_VA: u64 = 0x0040_0000;
            const CYCLES: usize = MAX_DYING_STUBS + 4;

            let host = LinuxHost::new();
            let code_reg = host.alloc_backing(PAGE_SIZE as usize).expect("code");
            // SAFETY: `code_reg.base` is a fresh writable page of `PAGE_SIZE` bytes.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    ARM64_GETPID_INSNS.as_ptr(),
                    code_reg.base as *mut u8,
                    ARM64_GETPID_INSNS.len(),
                );
            }

            let plat = SeccompTrapPlatform::new().expect("platform");
            for i in 0..CYCLES {
                let space = plat.new_address_space().expect("space");
                plat.map(
                    space,
                    GuestRange::new(CODE_VA, PAGE_SIZE),
                    MapSource::Extents(ExtentRun {
                        region: code_reg.id,
                        offset: 0,
                        len: PAGE_SIZE,
                    }),
                    Prot::READ.union(Prot::EXEC),
                )
                .expect("map code");

                let v0 = plat.new_vcpu(&VcpuConfig::default()).expect("v0");
                let v1 = plat.new_vcpu(&VcpuConfig::default()).expect("v1");
                let v2 = plat.new_vcpu(&VcpuConfig::default()).expect("v2");
                for (idx, v) in [v0, v1, v2].into_iter().enumerate() {
                    let mut regs = Arm64::init_user_regs(CODE_VA, 0x7eff_ff00_0000);
                    regs.pt.x[0] = idx as u64;
                    assert_eq!(plat.run(v, space, &mut regs), Ok(Exit::Syscall));
                }
                let s0 = plat.debug_vcpu_slot(space, v0).expect("slot 0");
                let s1 = plat.debug_vcpu_slot(space, v1).expect("slot 1");
                let s2 = plat.debug_vcpu_slot(space, v2).expect("slot 2");
                assert_ne!(s0.tid, s1.tid);
                assert_ne!(s1.tid, s2.tid);
                assert_ne!(s0.tid, s2.tid);

                if i % 2 == 0 {
                    // Unbind v1 and reuse its slot with v3, then destroy all vCPUs BEFORE space.
                    plat.destroy_vcpu(v1).expect("destroy v1");
                    let v3 = plat.new_vcpu(&VcpuConfig::default()).expect("v3");
                    let mut regs = Arm64::init_user_regs(CODE_VA, 0x7eff_ff00_0000);
                    assert_eq!(plat.run(v3, space, &mut regs), Ok(Exit::Syscall));
                    let s3 = plat.debug_vcpu_slot(space, v3).expect("slot 3");
                    assert_eq!(s3.tid, s1.tid, "v3 should reuse unbound slot 1");
                    plat.destroy_vcpu(v0).expect("destroy v0");
                    plat.destroy_vcpu(v2).expect("destroy v2");
                    plat.destroy_vcpu(v3).expect("destroy v3");
                    plat.destroy_address_space(space).expect("destroy space");
                } else {
                    // Destroy space BEFORE destroying any of the 3 bound vCPUs.
                    plat.destroy_address_space(space).expect("destroy space");
                    plat.destroy_vcpu(v0).expect("destroy v0");
                    plat.destroy_vcpu(v1).expect("destroy v1");
                    plat.destroy_vcpu(v2).expect("destroy v2");
                }
            }
            assert_eq!(
                plat.destroy_fast_count.load(Ordering::Relaxed),
                CYCLES as u64,
                "all multi-vCPU cycles should use the fast path"
            );
            assert_no_zombies_or_orphans_while_alive(&plat, Duration::from_secs(10));
            drop(plat);
            assert_echild_after_drop();
            host.release_region(code_reg.id).expect("release");
        },
    );
}

#[test]
fn slot_reap_synchronous_destroy_multi_vcpu_zero_orphans() {
    use crate::host::LinuxHost;
    use rvisor_kernel_arch::Arch;
    use rvisor_kernel_arch::arm64::{Arm64, PAGE_SIZE};
    use rvisor_kernel_core::{ExtentRun, Host};

    run_in_subreaper_child(
        "systrap::arm64::tests::handover::slot_reap_synchronous_destroy_multi_vcpu_zero_orphans",
        "RVISOR_SYSTRAP_ARM64_SLOT_REAP_T3",
        Duration::from_secs(90),
        || {
            const CODE_VA: u64 = 0x0040_0000;

            let host = LinuxHost::new();
            let code_reg = host.alloc_backing(PAGE_SIZE as usize).expect("code");
            // SAFETY: `code_reg.base` is a fresh writable page of `PAGE_SIZE` bytes.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    ARM64_GETPID_INSNS.as_ptr(),
                    code_reg.base as *mut u8,
                    ARM64_GETPID_INSNS.len(),
                );
            }

            let plat = SeccompTrapPlatform::new().expect("platform");
            for n_vcpus in [1usize, 3, 3, 3, 3] {
                let space = plat.new_address_space().expect("space");
                let stub_pid = plat.stub_pid(space).expect("stub_pid");
                plat.map(
                    space,
                    GuestRange::new(CODE_VA, PAGE_SIZE),
                    MapSource::Extents(ExtentRun {
                        region: code_reg.id,
                        offset: 0,
                        len: PAGE_SIZE,
                    }),
                    Prot::READ.union(Prot::EXEC),
                )
                .expect("map code");

                let mut vcpus = Vec::with_capacity(n_vcpus);
                let mut slot_tids = Vec::with_capacity(n_vcpus);
                for _ in 0..n_vcpus {
                    let v = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu");
                    let mut regs = Arm64::init_user_regs(CODE_VA, 0x7eff_ff00_0000);
                    assert_eq!(plat.run(v, space, &mut regs), Ok(Exit::Syscall));
                    slot_tids.push(plat.debug_vcpu_slot(space, v).expect("slot").tid);
                    vcpus.push(v);
                }

                // Holding an extra `Arc<StubProcess>` forces `Arc::try_unwrap` to return
                // `Err(stub)` inside `destroy_address_space`, taking `terminate_and_reap`.
                let held = plat.get_space(space).expect("hold Arc<StubProcess>");
                plat.destroy_address_space(space).expect("sync destroy");
                assert_eq!(
                    plat.destroy_fast_count.load(Ordering::Relaxed),
                    0,
                    "expected synchronous destroy path, not DyingStubs fast path"
                );

                // Immediately upon return, stub is reaped and every slot was auto-reaped.
                assert_pid_fully_reaped(stub_pid);
                for tid in slot_tids {
                    wait_proc_gone(tid, Duration::from_secs(5));
                }
                assert!(
                    zombie_children_of_self().is_empty(),
                    "zombie child remained after synchronous destroy"
                );
                let (rc, err) = waitpid_any_nowait_all();
                assert!(
                    rc == 0 || (rc == -1 && err == Errno::ECHILD.raw()),
                    "orphan left after synchronous destroy: waitpid(-1)={rc}, errno={err}"
                );

                drop(held);
                for v in vcpus {
                    plat.destroy_vcpu(v).expect("destroy vcpu");
                }
            }
            drop(plat);
            assert_echild_after_drop();
            host.release_region(code_reg.id).expect("release");
        },
    );
}

#[test]
fn slot_reap_destroy_before_run_and_pooled_stubs_zero_orphans() {
    use crate::host::LinuxHost;
    use rvisor_kernel_arch::Arch;
    use rvisor_kernel_arch::arm64::{Arm64, PAGE_SIZE};
    use rvisor_kernel_core::{ExtentRun, Host};

    run_in_subreaper_child(
        "systrap::arm64::tests::handover::slot_reap_destroy_before_run_and_pooled_stubs_zero_orphans",
        "RVISOR_SYSTRAP_ARM64_SLOT_REAP_T4",
        Duration::from_secs(120),
        || {
            const CODE_VA: u64 = 0x0040_0000;

            let host = LinuxHost::new();
            let code_reg = host.alloc_backing(PAGE_SIZE as usize).expect("code");
            // SAFETY: `code_reg.base` is a fresh writable page of `PAGE_SIZE` bytes.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    ARM64_GETPID_INSNS.as_ptr(),
                    code_reg.base as *mut u8,
                    ARM64_GETPID_INSNS.len(),
                );
            }

            // Part A: spaces destroyed before their first `run` (slot 0 kicked, never adopted).
            {
                let plat = SeccompTrapPlatform::new().expect("platform");
                // 16 immediate destroys (some slot-0 clones still in flight -> sync fallback).
                for _ in 0..16 {
                    let s = plat.new_address_space().expect("space");
                    plat.destroy_address_space(s).expect("immediate destroy");
                }
                // 8 destroys after slot 0's clone ack has landed -> non-blocking adoption.
                let fast_before = plat.destroy_fast_count.load(Ordering::Relaxed);
                for _ in 0..8 {
                    let s = plat.new_address_space().expect("space");
                    let stub = plat.get_space(s).expect("get_space");
                    let deadline = std::time::Instant::now() + Duration::from_secs(5);
                    loop {
                        // SAFETY: `shm_ptr` stays mapped while `stub` is alive.
                        let ack = unsafe { raw_atomic(&raw const (*stub.shm()).spawn_ack_seq) }
                            .load(Ordering::Acquire);
                        if ack == SLOT0_SPAWN_SEQ {
                            break;
                        }
                        assert!(
                            std::time::Instant::now() < deadline,
                            "slot 0 spawn ack did not land within 5s"
                        );
                        std::thread::sleep(Duration::from_micros(200));
                    }
                    drop(stub);
                    plat.destroy_address_space(s)
                        .expect("destroy completed unadopted slot 0");
                }
                let fast_after = plat.destroy_fast_count.load(Ordering::Relaxed);
                assert_eq!(
                    fast_after - fast_before,
                    8,
                    "completed unadopted slot 0 should use the fast path"
                );
                assert_no_zombies_or_orphans_while_alive(&plat, Duration::from_secs(10));
                drop(plat);
                assert_echild_after_drop();
            }

            // Part B: pooled stubs taken (run and never-run) and unused pool drop.
            {
                let plat = SeccompTrapPlatform::with_config(
                    SeccompTrapConfig::default().with_stub_pool_size(2),
                )
                .expect("platform");
                wait_for_pool_ready(&plat, 2, Duration::from_secs(20));

                let pooled_before = plat.debug_pooled_stub_pids();
                assert_eq!(pooled_before.len(), 2);
                for &stub_pid in &pooled_before {
                    assert!(
                        children_of_pid(stub_pid).is_empty(),
                        "unused pooled stub {stub_pid} must not spawn slot 0"
                    );
                }

                // Take 1st pooled stub: map, run 2 vCPUs, destroy.
                let s1 = plat.new_address_space().expect("pooled s1");
                let p1 = plat.stub_pid(s1).expect("p1");
                assert!(pooled_before.contains(&p1), "expected pool hit for s1");
                plat.map(
                    s1,
                    GuestRange::new(CODE_VA, PAGE_SIZE),
                    MapSource::Extents(ExtentRun {
                        region: code_reg.id,
                        offset: 0,
                        len: PAGE_SIZE,
                    }),
                    Prot::READ.union(Prot::EXEC),
                )
                .expect("map code");
                let v0 = plat.new_vcpu(&VcpuConfig::default()).expect("v0");
                let v1 = plat.new_vcpu(&VcpuConfig::default()).expect("v1");
                for v in [v0, v1] {
                    let mut regs = Arm64::init_user_regs(CODE_VA, 0x7eff_ff00_0000);
                    assert_eq!(plat.run(v, s1, &mut regs), Ok(Exit::Syscall));
                }
                plat.destroy_vcpu(v0).expect("destroy v0");
                plat.destroy_vcpu(v1).expect("destroy v1");
                plat.destroy_address_space(s1).expect("destroy s1");

                // Take 2nd pooled stub: destroy immediately before first `run`.
                let s2 = plat.new_address_space().expect("pooled s2");
                let p2 = plat.stub_pid(s2).expect("p2");
                assert!(pooled_before.contains(&p2), "expected pool hit for s2");
                plat.destroy_address_space(s2).expect("destroy s2");

                wait_for_pool_ready(&plat, 2, Duration::from_secs(20));
                assert_no_zombies_or_orphans_while_alive(&plat, Duration::from_secs(10));

                // Drop platform with 2 unused stubs ready in the pool.
                drop(plat);
                assert_echild_after_drop();
            }

            host.release_region(code_reg.id).expect("release");
        },
    );
}

#[test]
fn slot_reap_external_stub_sigkill_leaves_at_most_its_slots() {
    use crate::host::LinuxHost;
    use rvisor_kernel_arch::Arch;
    use rvisor_kernel_arch::arm64::{Arm64, PAGE_SIZE};
    use rvisor_kernel_core::{ExtentRun, Host};

    run_in_subreaper_child(
        "systrap::arm64::tests::handover::slot_reap_external_stub_sigkill_leaves_at_most_its_slots",
        "RVISOR_SYSTRAP_ARM64_SLOT_REAP_T6",
        Duration::from_secs(60),
        || {
            const CODE_VA: u64 = 0x0040_0000;

            let host = LinuxHost::new();
            let code_reg = host.alloc_backing(PAGE_SIZE as usize).expect("code");
            // SAFETY: `code_reg.base` is a fresh writable page of `PAGE_SIZE` bytes.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    ARM64_GETPID_INSNS.as_ptr(),
                    code_reg.base as *mut u8,
                    ARM64_GETPID_INSNS.len(),
                );
            }

            let plat = SeccompTrapPlatform::new().expect("platform");
            let space = plat.new_address_space().expect("space");
            let stub_pid = plat.stub_pid(space).expect("stub_pid");
            plat.map(
                space,
                GuestRange::new(CODE_VA, PAGE_SIZE),
                MapSource::Extents(ExtentRun {
                    region: code_reg.id,
                    offset: 0,
                    len: PAGE_SIZE,
                }),
                Prot::READ.union(Prot::EXEC),
            )
            .expect("map code");

            let v0 = plat.new_vcpu(&VcpuConfig::default()).expect("v0");
            let v1 = plat.new_vcpu(&VcpuConfig::default()).expect("v1");
            for v in [v0, v1] {
                let mut regs = Arm64::init_user_regs(CODE_VA, 0x7eff_ff00_0000);
                assert_eq!(plat.run(v, space, &mut regs), Ok(Exit::Syscall));
            }
            let s0 = plat.debug_vcpu_slot(space, v0).expect("slot 0");
            let s1 = plat.debug_vcpu_slot(space, v1).expect("slot 1");
            assert_ne!(s0.tid, s1.tid);

            // Abnormal path: kill ONLY the stub externally. Its slots die via kernel
            // `PR_SET_PDEATHSIG(SIGKILL)`; `kill` returns before any of that has happened,
            // and a slot can still run until it has.
            sys::kill(stub_pid, SIGKILL).expect("kill stub_pid");
            let slots = plat.get_space(space).expect("stub").all_slots();
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while !slots.iter().all(|s| s.exited()) {
                assert!(
                    std::time::Instant::now() < deadline,
                    "slots outlived their killed stub"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            drop(slots);

            let mut regs = Arm64::init_user_regs(CODE_VA, 0x7eff_ff00_0000);
            assert_eq!(
                plat.run(v0, space, &mut regs),
                Err(PlatformError::Backend(Errno::ESRCH.raw()))
            );
            assert_eq!(
                plat.run(v1, space, &mut regs),
                Err(PlatformError::Backend(Errno::ESRCH.raw()))
            );

            plat.destroy_vcpu(v0).expect("destroy v0");
            plat.destroy_vcpu(v1).expect("destroy v1");
            plat.destroy_address_space(space).expect("destroy space");
            drop(plat);

            // The platform reaped the stub itself. A slot that exits while a stub thread
            // is still alive is auto-reaped; one that exits after the last stub thread is
            // reparented here. Which happens depends on the order the stub's threads die
            // in, so the residue is some subset of the 2 slots and nothing else.
            assert_pid_fully_reaped(stub_pid);
            let mut reaped = Vec::new();
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            loop {
                let (rc, err) = waitpid_any_nowait_all();
                if rc > 0 {
                    reaped.push(rc);
                    continue;
                }
                if rc == -1 && err == Errno::ECHILD.raw() {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "reparented slots did not exit within 10s: reaped={reaped:?}"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            reaped.sort_unstable();
            reaped.dedup();
            assert!(
                reaped.iter().all(|t| [s0.tid, s1.tid].contains(t)),
                "reparented residue {reaped:?} must hold only the 2 slots \
                 ({}, {}), never stub {stub_pid}",
                s0.tid,
                s1.tid
            );
            wait_proc_gone(s0.tid, Duration::from_secs(5));
            wait_proc_gone(s1.tid, Duration::from_secs(5));
            assert_echild_after_drop();
            host.release_region(code_reg.id).expect("release");
        },
    );
}

#[test]
fn slot_reap_handover_abort_and_adopted_second_slot() {
    use crate::host::LinuxHost;
    use rvisor_kernel_arch::Arch;
    use rvisor_kernel_arch::arm64::{Arm64, PAGE_SIZE};
    use rvisor_kernel_core::{ExtentRun, Host};

    run_in_subreaper_child(
        "systrap::arm64::tests::handover::slot_reap_handover_abort_and_adopted_second_slot",
        "RVISOR_SYSTRAP_ARM64_SLOT_REAP_T7",
        Duration::from_secs(60),
        || {
            const CODE_VA: u64 = 0x0040_0000;
            const LIFELINE_NS: u64 = 100_000_000;

            let host = LinuxHost::new();
            let code_reg = host.alloc_backing(PAGE_SIZE as usize).expect("code");
            // SAFETY: `code_reg.base` is a fresh writable page of `PAGE_SIZE` bytes.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    ARM64_GETPID_INSNS.as_ptr(),
                    code_reg.base as *mut u8,
                    ARM64_GETPID_INSNS.len(),
                );
            }

            // Subcase A: handover abort in lifeline mode — Blue retains `is_child == true`,
            // stub auto-reaps both slots, Blue reaps the stub -> zero orphans.
            {
                let cfg = SeccompTrapConfig::default()
                    .with_handover_lifeline_ns(LIFELINE_NS)
                    .with_stub_pool_size(0);
                let blue = SeccompTrapPlatform::with_config(cfg).expect("blue");
                let green = SeccompTrapPlatform::with_config(cfg).expect("green");

                let space = blue.new_address_space().expect("space");
                blue.map(
                    space,
                    GuestRange::new(CODE_VA, PAGE_SIZE),
                    MapSource::Extents(ExtentRun {
                        region: code_reg.id,
                        offset: 0,
                        len: PAGE_SIZE,
                    }),
                    Prot::READ.union(Prot::EXEC),
                )
                .expect("map code");
                let v0 = blue.new_vcpu(&VcpuConfig::default()).expect("v0");
                let v1 = blue.new_vcpu(&VcpuConfig::default()).expect("v1");
                for v in [v0, v1] {
                    let mut regs = Arm64::init_user_regs(CODE_VA, 0x7eff_ff00_0000);
                    assert_eq!(blue.run(v, space, &mut regs), Ok(Exit::Syscall));
                }

                let (export, fds) = blue.export_space_live(space).expect("export");
                assert_eq!(export.slots.len(), 2);
                let staged = green.import_space_live(&export, fds).expect("import");
                drop(staged);
                blue.abort_space_handoff(space).expect("abort");

                let mut regs = Arm64::init_user_regs(CODE_VA, 0x7eff_ff00_0000);
                assert_eq!(blue.run(v0, space, &mut regs), Ok(Exit::Syscall));

                blue.destroy_vcpu(v0).expect("destroy v0");
                blue.destroy_vcpu(v1).expect("destroy v1");
                blue.destroy_address_space(space).expect("destroy space");
                drop(green);
                drop(blue);
                assert_echild_after_drop();
            }

            // Subcase B: committed handover — Green (`is_child == false`) adopts slot 0 and
            // spawns a new slot 1 after adoption. On teardown the adopted stub auto-reaps
            // both slot 0 and slot 1 before Green kills the stub; only `stub_pid` itself
            // remains for this process (its original parent, matching `main`) to reap.
            {
                let cfg = SeccompTrapConfig::default()
                    .with_handover_lifeline_ns(LIFELINE_NS)
                    .with_stub_pool_size(0);
                let blue = SeccompTrapPlatform::with_config(cfg).expect("blue");
                let green = SeccompTrapPlatform::with_config(cfg).expect("green");

                let space_b = blue.new_address_space().expect("space_b");
                let stub_pid = blue.stub_pid(space_b).expect("stub_pid");
                blue.map(
                    space_b,
                    GuestRange::new(CODE_VA, PAGE_SIZE),
                    MapSource::Extents(ExtentRun {
                        region: code_reg.id,
                        offset: 0,
                        len: PAGE_SIZE,
                    }),
                    Prot::READ.union(Prot::EXEC),
                )
                .expect("map code");
                let vb0 = blue.new_vcpu(&VcpuConfig::default()).expect("vb0");
                let mut regs = Arm64::init_user_regs(CODE_VA, 0x7eff_ff00_0000);
                assert_eq!(blue.run(vb0, space_b, &mut regs), Ok(Exit::Syscall));
                let slot0_tid = blue.debug_vcpu_slot(space_b, vb0).expect("slot 0").tid;

                let (export, fds) = blue.export_space_live(space_b).expect("export");
                let staged = green.import_space_live(&export, fds).expect("import");
                let space_g = green.activate_live_space(staged).expect("activate");
                blue.commit_space_handoff(space_b).expect("commit");
                blue.destroy_vcpu(vb0).expect("destroy vb0");
                drop(blue);

                // Green runs adopted slot 0 and spawns a second slot (slot 1) on the stub.
                let vg0 = green.new_vcpu(&VcpuConfig::default()).expect("vg0");
                let vg1 = green.new_vcpu(&VcpuConfig::default()).expect("vg1");
                let mut r0 = Arm64::init_user_regs(CODE_VA, 0x7eff_ff00_0000);
                let mut r1 = Arm64::init_user_regs(CODE_VA, 0x7eff_ff00_0000);
                assert_eq!(green.run(vg0, space_g, &mut r0), Ok(Exit::Syscall));
                assert_eq!(green.run(vg1, space_g, &mut r1), Ok(Exit::Syscall));
                let slot1_tid = green.debug_vcpu_slot(space_g, vg1).expect("slot 1").tid;
                assert_ne!(slot0_tid, slot1_tid);
                let mut stub_kids = children_of_pid(stub_pid);
                stub_kids.sort_unstable();
                let mut both_slots = vec![slot0_tid, slot1_tid];
                both_slots.sort_unstable();
                assert_eq!(stub_kids, both_slots);

                green.destroy_vcpu(vg0).expect("destroy vg0");
                green.destroy_vcpu(vg1).expect("destroy vg1");
                green
                    .destroy_address_space(space_g)
                    .expect("destroy space_g");
                drop(green);

                // Both slots were auto-reaped by `stub_pid` before Green killed `stub_pid`.
                wait_proc_gone(slot0_tid, Duration::from_secs(5));
                wait_proc_gone(slot1_tid, Duration::from_secs(5));

                // Green has `is_child == false` so it never calls `wait4(stub_pid)`,
                // leaving ONLY `stub_pid` (same as `main`) and ZERO slots for this process.
                let mut reaped = Vec::new();
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                loop {
                    let (rc, err) = waitpid_any_nowait_all();
                    if rc > 0 {
                        reaped.push(rc);
                        continue;
                    }
                    if rc == -1 && err == Errno::ECHILD.raw() {
                        break;
                    }
                    assert!(
                        std::time::Instant::now() < deadline,
                        "adopted stub still alive after Green teardown: reaped={reaped:?}"
                    );
                    std::thread::sleep(Duration::from_millis(1));
                }
                assert_eq!(
                    reaped,
                    vec![stub_pid],
                    "only stub_pid may remain for its parent; slots must be auto-reaped"
                );
            }

            host.release_region(code_reg.id).expect("release");
        },
    );
}
