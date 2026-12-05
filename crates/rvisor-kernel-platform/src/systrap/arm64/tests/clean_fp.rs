//! Unit tests for arm64 systrap clean-FP RPC skipping and default stub pool (#1483 D12e).

use core::sync::atomic::Ordering;
use std::time::Duration;

use rvisor_kernel_arch::Regs;
use rvisor_kernel_arch::arm64::FpState;
use rvisor_kernel_core::{
    Exit, ExtentRun, GuestRange, Host, MapSource, Platform, Prot, SpaceId, VcpuConfig,
};

use super::super::super::SeccompTrapConfig;
use super::super::platform::SeccompTrapPlatform;
use super::wait_for_pool_ready;
use crate::host::LinuxHost;

const CODE_VA: u64 = 0x0000_0000_0040_0000;
const PAGE: usize = 4096;

/// `mov x8, #172 (SYS_getpid); svc #0`
const GUEST_GETPID: [u32; 2] = [0xd280_1588, 0xd400_0001];

/// `dup v0.2d, x0; mov x8, #172; svc #0` — writes a caller-supplied 64-bit pattern into `v0`
/// (verified AArch64 encoding: `0x4e08_0c00` = `dup v0.2d, x0`).
const GUEST_SET_V0_AND_GETPID: [u32; 3] = [0x4e08_0c00, 0xd280_1588, 0xd400_0001];

fn map_guest_code(
    host: &LinuxHost,
    plat: &SeccompTrapPlatform,
    space: SpaceId,
    insns: &[u32],
) -> rvisor_kernel_core::HostRegion {
    let reg = host.alloc_backing(PAGE).expect("alloc code");
    for (i, &w) in insns.iter().enumerate() {
        // SAFETY: `reg.base` points to 4 KiB writable backing memory.
        unsafe { (reg.base as *mut u32).add(i).write_volatile(w) };
    }
    plat.map(
        space,
        GuestRange::new(CODE_VA, PAGE as u64),
        MapSource::Extents(ExtentRun {
            region: reg.id,
            offset: 0,
            len: PAGE as u64,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    reg
}

#[test]
fn arm64_default_config_enables_stub_pool_size_one() {
    let host = LinuxHost::new();
    let plat =
        SeccompTrapPlatform::with_registry(host.registry()).expect("default SeccompTrapPlatform");
    assert_eq!(plat.config().stub_pool_size, 1);
    wait_for_pool_ready(&plat, 1, Duration::from_secs(5));
    let pooled = plat.debug_pooled_stub_pids();
    assert_eq!(pooled.len(), 1);
    let space = plat.new_address_space().expect("new_address_space");
    assert_eq!(plat.stub_pid(space), Some(pooled[0]));
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
}

#[test]
fn fresh_slot_zero_fp_and_execve_teardown_skip_fp_rpcs() {
    let host = LinuxHost::new();
    let plat = SeccompTrapPlatform::with_registry_and_config(
        host.registry(),
        SeccompTrapConfig::default().with_stub_pool_size(0),
    )
    .expect("platform");
    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let zero_fp = FpState::default().to_le_bytes();

    // 1. Fresh space + zero FP: first `run()` skips `CMD_SET_FP` (slot is born zeroed).
    let space1 = plat.new_address_space().expect("space1");
    let code1 = map_guest_code(&host, &plat, space1, &GUEST_GETPID);
    plat.set_fp_state(vcpu, &zero_fp).expect("set zero fp");
    let mut regs = Regs::default();
    regs.pt.pc = CODE_VA;
    assert_eq!(
        plat.run(vcpu, space1, &mut regs).expect("run space1"),
        Exit::Syscall
    );
    assert_eq!(
        plat.fp_set_rpc_count.load(Ordering::Relaxed),
        0,
        "fresh slot + zero FP must skip CMD_SET_FP"
    );
    assert_eq!(plat.fp_get_rpc_count.load(Ordering::Relaxed), 0);

    // 2. Repeated `get_fp_state` without intervening `run()` issues at most one `CMD_GET_FP`.
    let mut buf1 = [0xffu8; FpState::SIZE];
    let mut buf2 = [0xffu8; FpState::SIZE];
    plat.get_fp_state(vcpu, &mut buf1).expect("get_fp 1");
    assert_eq!(buf1, zero_fp);
    assert_eq!(plat.fp_get_rpc_count.load(Ordering::Relaxed), 1);
    plat.get_fp_state(vcpu, &mut buf2).expect("get_fp 2");
    assert_eq!(buf2, zero_fp);
    assert_eq!(
        plat.fp_get_rpc_count.load(Ordering::Relaxed),
        1,
        "second get_fp_state without guest execution must skip CMD_GET_FP"
    );

    // 3. Space migration after `get_fp_state` (clean slot!) skips both `CMD_GET_FP` and `CMD_SET_FP`.
    let space2 = plat.new_address_space().expect("space2");
    let code2 = map_guest_code(&host, &plat, space2, &GUEST_GETPID);
    let mut regs2 = Regs::default();
    regs2.pt.pc = CODE_VA;
    assert_eq!(
        plat.run(vcpu, space2, &mut regs2).expect("run space2"),
        Exit::Syscall
    );
    assert_eq!(
        plat.fp_get_rpc_count.load(Ordering::Relaxed),
        1,
        "migrating clean FP off space1 must skip CMD_GET_FP"
    );
    assert_eq!(
        plat.fp_set_rpc_count.load(Ordering::Relaxed),
        0,
        "fresh space2 slot + zero FP must skip CMD_SET_FP"
    );

    // 4. `execve` teardown pattern: `set_fp_state(zero)` then `destroy_address_space(space2)`
    //    must skip `CMD_GET_FP` on dying `space2` (warden already replaced vCPU FP).
    plat.set_fp_state(vcpu, &zero_fp)
        .expect("set zero fp before destroy");
    plat.destroy_address_space(space2).expect("destroy space2");
    assert_eq!(
        plat.fp_get_rpc_count.load(Ordering::Relaxed),
        1,
        "destroy_address_space must skip CMD_GET_FP when vCPU FP is already dirty/overridden"
    );

    plat.destroy_address_space(space1).expect("destroy space1");
    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    host.release_region(code2.id).expect("release code2");
    host.release_region(code1.id).expect("release code1");
}

#[test]
fn dirty_guest_fp_survives_destroy_and_recycled_slot_wipes_stale_fp() {
    let host = LinuxHost::new();
    let plat = SeccompTrapPlatform::with_registry_and_config(
        host.registry(),
        SeccompTrapConfig::default().with_stub_pool_size(0),
    )
    .expect("platform");
    let vcpu1 = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu1");
    let space = plat.new_address_space().expect("space");
    let code = map_guest_code(&host, &plat, space, &GUEST_SET_V0_AND_GETPID);

    // Guest writes non-zero `0x1122_3344_5566_7788` into both lanes of `v0`.
    let pattern: u64 = 0x1122_3344_5566_7788;
    let mut regs = Regs::default();
    regs.pt.pc = CODE_VA;
    regs.pt.x[0] = pattern;
    assert_eq!(
        plat.run(vcpu1, space, &mut regs).expect("run guest v0 set"),
        Exit::Syscall
    );

    // Verify guest FP is preserved when `destroy_address_space` pulls dirty FP.
    let space_keep = plat.new_address_space().expect("space_keep");
    let code_keep = map_guest_code(&host, &plat, space_keep, &GUEST_GETPID);
    plat.destroy_address_space(space).expect("destroy space");
    assert_eq!(
        plat.fp_get_rpc_count.load(Ordering::Relaxed),
        1,
        "destroy_address_space must pull dirty guest FP when not overridden"
    );
    let mut pulled_bytes = [0u8; FpState::SIZE];
    plat.get_fp_state(vcpu1, &mut pulled_bytes)
        .expect("get pulled fp");
    let pulled = FpState::from_le_bytes(&pulled_bytes);
    assert_eq!(pulled.vregs[0], [pattern, pattern]);

    // Now test slot recycling inside one space: `vcpu1` dirties slot 0 with non-zero FP,
    // `reset_vcpu(vcpu1)` releases slot 0, and `vcpu2` (wanting zero FP) reuses slot 0.
    // Because slot 0 is no longer `fp_is_zero`, `CMD_SET_FP` MUST run to wipe `v0`!
    let mut regs_keep = Regs::default();
    regs_keep.pt.pc = CODE_VA;
    let set_before = plat.fp_set_rpc_count.load(Ordering::Relaxed);
    assert_eq!(
        plat.run(vcpu1, space_keep, &mut regs_keep)
            .expect("run vcpu1 on space_keep"),
        Exit::Syscall
    );
    assert_eq!(
        plat.fp_set_rpc_count.load(Ordering::Relaxed),
        set_before + 1,
        "non-zero FP must issue CMD_SET_FP on fresh slot"
    );

    plat.reset_vcpu(vcpu1).expect("reset vcpu1");
    let vcpu2 = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu2");
    let zero_fp = FpState::default().to_le_bytes();
    plat.set_fp_state(vcpu2, &zero_fp).expect("set zero vcpu2");
    let mut regs2 = Regs::default();
    regs2.pt.pc = CODE_VA;
    let set_before_v2 = plat.fp_set_rpc_count.load(Ordering::Relaxed);
    assert_eq!(
        plat.run(vcpu2, space_keep, &mut regs2)
            .expect("run vcpu2 on recycled slot 0"),
        Exit::Syscall
    );
    assert_eq!(
        plat.fp_set_rpc_count.load(Ordering::Relaxed),
        set_before_v2 + 1,
        "recycled dirty slot MUST issue CMD_SET_FP even for zero FP to prevent cross-task leak"
    );
    let mut v2_bytes = [0xffu8; FpState::SIZE];
    plat.get_fp_state(vcpu2, &mut v2_bytes).expect("get v2 fp");
    assert_eq!(
        v2_bytes, zero_fp,
        "vcpu2 must observe clean zero FP, never vcpu1's stale v0"
    );

    plat.destroy_address_space(space_keep)
        .expect("destroy space_keep");
    plat.destroy_vcpu(vcpu2).expect("destroy vcpu2");
    plat.destroy_vcpu(vcpu1).expect("destroy vcpu1");
    host.release_region(code_keep.id)
        .expect("release code_keep");
    host.release_region(code.id).expect("release code");
}
