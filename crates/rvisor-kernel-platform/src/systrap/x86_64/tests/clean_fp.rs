//! Unit tests for clean-FP RPC skipping (`CMD_GET_FP` / `CMD_SET_FP`) and
//! x86-64 default `FCW`/`MXCSR`/XMM initialization correctness.

use core::sync::atomic::Ordering;
use std::sync::Arc;

use rvisor_kernel_arch::Arch as _;
use rvisor_kernel_arch::x86_64::{FpState, X86_64};
use rvisor_kernel_core::{
    Exit, ExtentRun, GuestRange, Host as _, MapSource, Platform, Prot, VcpuConfig, VcpuId,
};

use super::super::super::SeccompTrapConfig;
use super::super::abi::{has_kernel_fsgsbase, host_mxcsr_mask, host_xsave};
use super::super::platform::SeccompTrapPlatform;
use crate::host::{BackingRegistry, LinuxHost};

const CODE_VA: u64 = 0x0040_0000;
const STACK_VA: u64 = 0x0041_0000;
const XMM0_RANGE: core::ops::Range<usize> = 160..176;
const XMM1_RANGE: core::ops::Range<usize> = 176..192;
const XSTATE_BV_OFFSET: usize = 512;

fn write_code(base: usize, code: &[u8]) {
    // SAFETY: Caller provides a freshly allocated 4 KiB writable `HostRegion`.
    unsafe {
        core::ptr::copy_nonoverlapping(code.as_ptr(), base as *mut u8, code.len());
    }
}

fn read_u16_le(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes(buf[off..off + 2].try_into().unwrap())
}

fn read_u32_le(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(buf[off..off + 4].try_into().unwrap())
}

#[test]
fn fresh_vcpu_skips_set_fp_and_preserves_default_fcw_mxcsr_xmm() {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat =
        SeccompTrapPlatform::with_registry_and_config(registry, SeccompTrapConfig::default())
            .expect("SeccompTrapPlatform::new");

    let code_region = host.alloc_backing(4096).expect("alloc code");
    let stack_region = host.alloc_backing(4096).expect("alloc stack");
    // `mov eax, 39 (SYS_getpid); syscall; jmp -7`
    write_code(
        code_region.base,
        &[0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05, 0xeb, 0xf7],
    );

    let space = plat.new_address_space().expect("new_address_space");
    plat.map(
        space,
        GuestRange::new(CODE_VA, 4096),
        MapSource::Extents(ExtentRun {
            region: code_region.id,
            offset: 0,
            len: 4096,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    plat.map(
        space,
        GuestRange::new(STACK_VA, 4096),
        MapSource::Extents(ExtentRun {
            region: stack_region.id,
            offset: 0,
            len: 4096,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack");

    let vcpu = plat
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu");
    let mut regs = X86_64::init_user_regs(CODE_VA, STACK_VA + 0x800);

    // First run of a fresh vCPU on a fresh stub skips `CMD_SET_FP` completely.
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(plat.debug_fp_rpc_counts(space), Some((0, 0)));

    // First `get_fp_state` after guest execution issues 1 `CMD_GET_FP` and sees exact
    // architectural defaults (`FCW = 0x037f`, `MXCSR = 0x1f80`, all XMM regs zeroed).
    let sz = host_xsave().size;
    let mut fp1 = vec![0u8; sz];
    plat.get_fp_state(vcpu, &mut fp1).expect("get_fp_state #1");
    assert_eq!(plat.debug_fp_rpc_counts(space), Some((1, 0)));
    assert_eq!(read_u16_le(&fp1, 0), FpState::DEFAULT_FCW);
    assert_eq!(read_u32_le(&fp1, 24), FpState::DEFAULT_MXCSR);
    assert_eq!(&fp1[160..416], &[0u8; 256]);

    // Second `get_fp_state` without an intervening `run()` skips `CMD_GET_FP`.
    let mut fp2 = vec![0u8; sz];
    plat.get_fp_state(vcpu, &mut fp2).expect("get_fp_state #2");
    assert_eq!(plat.debug_fp_rpc_counts(space), Some((1, 0)));
    assert_eq!(fp1, fp2);

    // Setting the identical default state while clean skips `CMD_SET_FP` on the next `run()`.
    plat.set_fp_state(vcpu, &fp1).expect("set_fp_state default");
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(plat.debug_fp_rpc_counts(space), Some((1, 0)));

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(code_region.id).expect("free code");
    host.release_region(stack_region.id).expect("free stack");
}

#[test]
fn dirty_fp_state_round_trips_xmm_mxcsr_fcw_and_skips_redundant_rpcs() {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat =
        SeccompTrapPlatform::with_registry_and_config(registry, SeccompTrapConfig::default())
            .expect("SeccompTrapPlatform::new");

    let code_region = host.alloc_backing(4096).expect("alloc code");
    let stack_region = host.alloc_backing(4096).expect("alloc stack");
    // `pcmpeqd xmm1, xmm1` (66 0f 76 c9); `mov eax, 39; syscall; jmp -11`
    write_code(
        code_region.base,
        &[
            0x66, 0x0f, 0x76, 0xc9, 0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05, 0xeb, 0xf3,
        ],
    );

    let space = plat.new_address_space().expect("new_address_space");
    plat.map(
        space,
        GuestRange::new(CODE_VA, 4096),
        MapSource::Extents(ExtentRun {
            region: code_region.id,
            offset: 0,
            len: 4096,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    plat.map(
        space,
        GuestRange::new(STACK_VA, 4096),
        MapSource::Extents(ExtentRun {
            region: stack_region.id,
            offset: 0,
            len: 4096,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack");

    let vcpu = plat
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu");

    let sz = host_xsave().size;
    let mut custom = vec![0u8; sz];
    plat.get_fp_state(vcpu, &mut custom)
        .expect("initial get_fp_state");
    // Custom FCW (0x027f), custom MXCSR (round-down 0x3f80), custom XMM0 pattern.
    let custom_fcw: u16 = 0x027f;
    let custom_mxcsr: u32 = 0x3f80 & host_mxcsr_mask();
    custom[0..2].copy_from_slice(&custom_fcw.to_le_bytes());
    custom[24..28].copy_from_slice(&custom_mxcsr.to_le_bytes());
    custom[XMM0_RANGE].copy_from_slice(&[0x42; 16]);
    if host_xsave().has_header() {
        custom[XSTATE_BV_OFFSET] |= 0b11;
    }

    plat.set_fp_state(vcpu, &custom).expect("set_fp_state");

    let mut regs = X86_64::init_user_regs(CODE_VA, STACK_VA + 0x800);
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(plat.debug_fp_rpc_counts(space), Some((0, 1)));

    // Second run on the same vCPU/slot does not re-send `CMD_SET_FP`.
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(plat.debug_fp_rpc_counts(space), Some((0, 1)));

    let mut out = vec![0u8; sz];
    plat.get_fp_state(vcpu, &mut out).expect("get_fp_state #1");
    assert_eq!(plat.debug_fp_rpc_counts(space), Some((1, 1)));
    assert_eq!(read_u16_le(&out, 0), custom_fcw);
    assert_eq!(read_u32_le(&out, 24), custom_mxcsr);
    assert_eq!(&out[XMM0_RANGE], &[0x42; 16]);
    assert_eq!(&out[XMM1_RANGE], &[0xff; 16]);

    // Redundant `get_fp_state` and identical `set_fp_state` skip RPCs while clean.
    let mut out2 = vec![0u8; sz];
    plat.get_fp_state(vcpu, &mut out2).expect("get_fp_state #2");
    assert_eq!(plat.debug_fp_rpc_counts(space), Some((1, 1)));
    assert_eq!(out, out2);

    plat.set_fp_state(vcpu, &out)
        .expect("set_fp_state identical");
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(plat.debug_fp_rpc_counts(space), Some((1, 1)));

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(code_region.id).expect("free code");
    host.release_region(stack_region.id).expect("free stack");
}

#[test]
fn destroy_address_space_skips_get_fp_when_clean_or_fp_dirty() {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat =
        SeccompTrapPlatform::with_registry_and_config(registry, SeccompTrapConfig::default())
            .expect("SeccompTrapPlatform::new");

    let code_region = host.alloc_backing(4096).expect("alloc code");
    let stack_region = host.alloc_backing(4096).expect("alloc stack");
    write_code(
        code_region.base,
        &[0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05, 0xeb, 0xf7],
    );

    let vcpu = plat
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu");
    let sz = host_xsave().size;

    // Case 1: vCPU ran, then `get_fp_state` synced it (`fp_dirty_from_guest == false`).
    // `destroy_address_space` must not issue a second `CMD_GET_FP`.
    let space1 = plat.new_address_space().expect("new_address_space #1");
    plat.map(
        space1,
        GuestRange::new(CODE_VA, 4096),
        MapSource::Extents(ExtentRun {
            region: code_region.id,
            offset: 0,
            len: 4096,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code #1");
    plat.map(
        space1,
        GuestRange::new(STACK_VA, 4096),
        MapSource::Extents(ExtentRun {
            region: stack_region.id,
            offset: 0,
            len: 4096,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack #1");
    let stub1 = plat.get_space(space1).expect("get_space #1");
    let mut regs = X86_64::init_user_regs(CODE_VA, STACK_VA + 0x800);
    assert_eq!(plat.run(vcpu, space1, &mut regs), Ok(Exit::Syscall));
    let mut fp = vec![0u8; sz];
    plat.get_fp_state(vcpu, &mut fp).expect("sync fp");
    assert_eq!(stub1.fp_get_rpc_count.load(Ordering::Relaxed), 1);
    plat.destroy_address_space(space1).expect("destroy #1");
    assert_eq!(stub1.fp_get_rpc_count.load(Ordering::Relaxed), 1);
    drop(stub1);

    // Case 2: vCPU ran (`fp_dirty_from_guest == true`), then `set_fp_state` marked `fp_dirty`.
    // `destroy_address_space` must skip `CMD_GET_FP`.
    let space2 = plat.new_address_space().expect("new_address_space #2");
    plat.map(
        space2,
        GuestRange::new(CODE_VA, 4096),
        MapSource::Extents(ExtentRun {
            region: code_region.id,
            offset: 0,
            len: 4096,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code #2");
    plat.map(
        space2,
        GuestRange::new(STACK_VA, 4096),
        MapSource::Extents(ExtentRun {
            region: stack_region.id,
            offset: 0,
            len: 4096,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack #2");
    let stub2 = plat.get_space(space2).expect("get_space #2");
    let mut regs2 = X86_64::init_user_regs(CODE_VA, STACK_VA + 0x800);
    assert_eq!(plat.run(vcpu, space2, &mut regs2), Ok(Exit::Syscall));
    fp[XMM0_RANGE].fill(0x77);
    if host_xsave().has_header() {
        fp[XSTATE_BV_OFFSET] |= 0b11;
    }
    plat.set_fp_state(vcpu, &fp).expect("set_fp_state dirty");
    plat.destroy_address_space(space2).expect("destroy #2");
    assert_eq!(stub2.fp_get_rpc_count.load(Ordering::Relaxed), 0);
    drop(stub2);

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    host.release_region(code_region.id).expect("free code");
    host.release_region(stack_region.id).expect("free stack");
}

#[test]
fn usertrap_patched_run_marks_fp_dirty_from_guest() {
    if !has_kernel_fsgsbase() {
        return;
    }
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let cfg = SeccompTrapConfig {
        patch_threshold: 2,
        ..SeccompTrapConfig::default()
    };
    let plat =
        SeccompTrapPlatform::with_registry_and_config(registry, cfg).expect("SeccompTrapPlatform");

    let code_region = host.alloc_backing(4096).expect("alloc code");
    let stack_region = host.alloc_backing(4096).expect("alloc stack");
    // Loop:
    //   0: mov eax, 39; syscall         (7 bytes, patched on trap #2)
    //   7: pcmpeqd xmm0, xmm0           (4 bytes: 66 0f 76 c0)
    //  11: jmp 0                        (2 bytes: eb f3)
    write_code(
        code_region.base,
        &[
            0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05, 0x66, 0x0f, 0x76, 0xc0, 0xeb, 0xf3,
        ],
    );

    let space = plat.new_address_space().expect("new_address_space");
    plat.map(
        space,
        GuestRange::new(CODE_VA, 4096),
        MapSource::Extents(ExtentRun {
            region: code_region.id,
            offset: 0,
            len: 4096,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    plat.map(
        space,
        GuestRange::new(STACK_VA, 4096),
        MapSource::Extents(ExtentRun {
            region: stack_region.id,
            offset: 0,
            len: 4096,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack");

    let vcpu = plat
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu");
    let mut regs = X86_64::init_user_regs(CODE_VA, STACK_VA + 0x800);

    // Run 2 traps so the site gets patched.
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert!(
        plat.debug_usertrap_stats(space)
            .is_some_and(|s| s.patched_sites >= 1)
    );

    // Sync FP while XMM0 is still all 0xff from iteration 1, then reset XMM0 to zero.
    let sz = host_xsave().size;
    let mut zero_fp = vec![0u8; sz];
    plat.get_fp_state(vcpu, &mut zero_fp).expect("get_fp_state");
    zero_fp[XMM0_RANGE].fill(0);
    plat.set_fp_state(vcpu, &zero_fp).expect("reset xmm0");

    // Run once more through the patched path: guest executes `pcmpeqd xmm0, xmm0` then
    // enters the patched syscall site.
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert!(
        plat.debug_usertrap_stats(space)
            .is_some_and(|s| s.patched_exits >= 1)
    );

    // `get_fp_state` must see `fp_dirty_from_guest == true` and read back `[0xff; 16]`.
    let mut after = vec![0u8; sz];
    plat.get_fp_state(vcpu, &mut after)
        .expect("get_fp_state after patched run");
    assert_eq!(&after[XMM0_RANGE], &[0xff; 16]);

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(code_region.id).expect("free code");
    host.release_region(stack_region.id).expect("free stack");
}
