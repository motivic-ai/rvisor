//! Unit tests for batched `mprotect` (`MM_CMD_MPROTECT_BATCH` + `SeccompTrapPlatform::protect_batch`).

use std::sync::Arc;

use rvisor_kernel_arch::Arch as _;
use rvisor_kernel_arch::x86_64::{X86_64, X86_64_LAYOUT};
use rvisor_kernel_core::{
    Access, Exit, ExtentRun, GuestRange, Host as _, MapSource, Platform, PlatformError, Prot,
    SpaceId, VcpuConfig, VcpuId,
};

use super::super::super::SeccompTrapConfig;
use super::super::abi::{MAX_MPROTECT_BATCH, has_kernel_fsgsbase};
use super::super::platform::SeccompTrapPlatform;
use crate::host::{BackingRegistry, LinuxHost};

const CODE_VA: u64 = 0x0040_0000;
const STACK_VA: u64 = 0x0041_0000;
const DATA_VA: u64 = 0x0100_0000;
const PAGE: u64 = 4096;

fn write_code(base: usize, code: &[u8]) {
    // SAFETY: Caller provides a freshly allocated 4 KiB writable `HostRegion`.
    unsafe {
        core::ptr::copy_nonoverlapping(code.as_ptr(), base as *mut u8, code.len());
    }
}

#[test]
fn protect_batch_empty_and_unknown_space() {
    let plat = SeccompTrapPlatform::new().expect("SeccompTrapPlatform::new");
    assert_eq!(
        plat.protect_batch(SpaceId(999_999), &[]),
        Err(PlatformError::InvalidArgument)
    );
    let space = plat.new_address_space().expect("new_address_space");
    assert_eq!(plat.protect_batch(space, &[]), Ok(()));
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
}

#[test]
fn protect_batch_single_16_and_multi_chunk_enforces_guest_faults() {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat =
        SeccompTrapPlatform::with_registry_and_config(registry, SeccompTrapConfig::default())
            .expect("SeccompTrapPlatform::new");

    let n_pages = MAX_MPROTECT_BATCH + 32; // 160 pages -> 2 batch RPC chunks (128 + 32)
    let code_region = host.alloc_backing(PAGE as usize).expect("alloc code");
    let stack_region = host.alloc_backing(PAGE as usize).expect("alloc stack");
    let data_region = host
        .alloc_backing(n_pages * PAGE as usize)
        .expect("alloc data");

    // Two tiny guest routines on CODE_VA:
    // +0x00: write byte `mov byte ptr [rdi], 0x55; mov eax, 39; syscall`
    // +0x10: read byte  `movzx eax, byte ptr [rdi]; mov eax, 39; syscall`
    let mut code = [0x90u8; 32];
    code[0..10].copy_from_slice(&[0xc6, 0x07, 0x55, 0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05]);
    code[16..26].copy_from_slice(&[0x0f, 0xb6, 0x07, 0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05]);
    write_code(code_region.base, &code);

    let space = plat.new_address_space().expect("new_address_space");
    plat.map(
        space,
        GuestRange::new(CODE_VA, PAGE),
        MapSource::Extents(ExtentRun {
            region: code_region.id,
            offset: 0,
            len: PAGE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    plat.map(
        space,
        GuestRange::new(STACK_VA, PAGE),
        MapSource::Extents(ExtentRun {
            region: stack_region.id,
            offset: 0,
            len: PAGE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack");
    plat.map(
        space,
        GuestRange::new(DATA_VA, (n_pages as u64) * PAGE),
        MapSource::Extents(ExtentRun {
            region: data_region.id,
            offset: 0,
            len: (n_pages as u64) * PAGE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map data");

    let vcpu = plat
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu");

    let run_write = |addr: u64| {
        let mut regs = X86_64::init_user_regs(CODE_VA, STACK_VA + 0x800);
        regs.rdi = addr;
        plat.run(vcpu, space, &mut regs).expect("run write")
    };
    let run_read = |addr: u64| {
        let mut regs = X86_64::init_user_regs(CODE_VA + 16, STACK_VA + 0x800);
        regs.rdi = addr;
        plat.run(vcpu, space, &mut regs).expect("run read")
    };

    // 1-op batch: mark page 0 read-only -> write faults, read succeeds.
    plat.protect_batch(space, &[(GuestRange::new(DATA_VA, PAGE), Prot::READ)])
        .expect("1-op batch");
    assert_eq!(
        run_write(DATA_VA),
        Exit::Fault {
            addr: DATA_VA,
            access: Access::WRITE,
        }
    );
    assert_eq!(run_read(DATA_VA), Exit::Syscall);

    // 16-op batch: alternating PROT_NONE and PROT_READ.
    let ops16: Vec<(GuestRange, Prot)> = (0..16u64)
        .map(|i| {
            let prot = if i % 2 == 0 { Prot::NONE } else { Prot::READ };
            (GuestRange::new(DATA_VA + i * PAGE, PAGE), prot)
        })
        .collect();
    plat.protect_batch(space, &ops16).expect("16-op batch");
    assert_eq!(
        run_read(DATA_VA),
        Exit::Fault {
            addr: DATA_VA,
            access: Access::READ,
        }
    );
    assert_eq!(run_read(DATA_VA + PAGE), Exit::Syscall);
    assert_eq!(
        run_write(DATA_VA + PAGE),
        Exit::Fault {
            addr: DATA_VA + PAGE,
            access: Access::WRITE,
        }
    );

    // > MAX_MPROTECT_BATCH (160 ops): mark all pages PROT_READ across 2 chunks.
    let ops_ro: Vec<(GuestRange, Prot)> = (0..n_pages as u64)
        .map(|i| (GuestRange::new(DATA_VA + i * PAGE, PAGE), Prot::READ))
        .collect();
    plat.protect_batch(space, &ops_ro)
        .expect("multi-chunk RO batch");
    let last_va = DATA_VA + ((n_pages - 1) as u64) * PAGE;
    assert_eq!(
        run_write(DATA_VA),
        Exit::Fault {
            addr: DATA_VA,
            access: Access::WRITE,
        }
    );
    assert_eq!(
        run_write(last_va),
        Exit::Fault {
            addr: last_va,
            access: Access::WRITE,
        }
    );

    // Restore all 160 pages to PROT_READ_WRITE in one multi-chunk batch.
    let ops_rw: Vec<(GuestRange, Prot)> = (0..n_pages as u64)
        .map(|i| {
            (
                GuestRange::new(DATA_VA + i * PAGE, PAGE),
                Prot::READ.union(Prot::WRITE),
            )
        })
        .collect();
    plat.protect_batch(space, &ops_rw)
        .expect("multi-chunk RW batch");
    assert_eq!(run_write(DATA_VA), Exit::Syscall);
    assert_eq!(run_write(last_va), Exit::Syscall);

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(code_region.id).expect("free code");
    host.release_region(stack_region.id).expect("free stack");
    host.release_region(data_region.id).expect("free data");
}

#[test]
fn protect_batch_invalid_range_fails_before_mutating_earlier_ops() {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat =
        SeccompTrapPlatform::with_registry_and_config(registry, SeccompTrapConfig::default())
            .expect("SeccompTrapPlatform::new");

    let code_region = host.alloc_backing(PAGE as usize).expect("alloc code");
    let stack_region = host.alloc_backing(PAGE as usize).expect("alloc stack");
    let data_region = host.alloc_backing(PAGE as usize).expect("alloc data");
    // `mov byte ptr [rdi], 0xaa; mov eax, 39; syscall`
    write_code(
        code_region.base,
        &[0xc6, 0x07, 0xaa, 0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05],
    );

    let space = plat.new_address_space().expect("new_address_space");
    plat.map(
        space,
        GuestRange::new(CODE_VA, PAGE),
        MapSource::Extents(ExtentRun {
            region: code_region.id,
            offset: 0,
            len: PAGE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    plat.map(
        space,
        GuestRange::new(STACK_VA, PAGE),
        MapSource::Extents(ExtentRun {
            region: stack_region.id,
            offset: 0,
            len: PAGE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map stack");
    plat.map(
        space,
        GuestRange::new(DATA_VA, PAGE),
        MapSource::Extents(ExtentRun {
            region: data_region.id,
            offset: 0,
            len: PAGE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map data");

    // Second op targets `stub_reserved` -> must fail validation before mutating op 0.
    let err = plat.protect_batch(
        space,
        &[
            (GuestRange::new(DATA_VA, PAGE), Prot::NONE),
            (
                GuestRange::new(X86_64_LAYOUT.stub_reserved.start, PAGE),
                Prot::READ,
            ),
        ],
    );
    assert!(err.is_err());

    // Second op unaligned -> must also fail validation before mutating op 0.
    let err2 = plat.protect_batch(
        space,
        &[
            (GuestRange::new(DATA_VA, PAGE), Prot::NONE),
            (GuestRange::new(DATA_VA + 1, PAGE), Prot::READ),
        ],
    );
    assert!(err2.is_err());

    // Verify DATA_VA is still writable (op 0 was never applied).
    let vcpu = plat
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu");
    let mut regs = X86_64::init_user_regs(CODE_VA, STACK_VA + 0x800);
    regs.rdi = DATA_VA;
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(code_region.id).expect("free code");
    host.release_region(stack_region.id).expect("free stack");
    host.release_region(data_region.id).expect("free data");
}

#[test]
fn protect_batch_restores_usertrap_patched_pages() {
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

    let code_region = host.alloc_backing(PAGE as usize).expect("alloc code");
    let stack_region = host.alloc_backing(PAGE as usize).expect("alloc stack");
    // `mov eax, 39; syscall; jmp 0`
    write_code(
        code_region.base,
        &[0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05, 0xeb, 0xf7],
    );

    let space = plat.new_address_space().expect("new_address_space");
    plat.map(
        space,
        GuestRange::new(CODE_VA, PAGE),
        MapSource::Extents(ExtentRun {
            region: code_region.id,
            offset: 0,
            len: PAGE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    plat.map(
        space,
        GuestRange::new(STACK_VA, PAGE),
        MapSource::Extents(ExtentRun {
            region: stack_region.id,
            offset: 0,
            len: PAGE,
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
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(
        plat.debug_usertrap_stats(space).map(|s| s.patched_sites),
        Some(1)
    );

    // Batch-protect the patched code page to READ_WRITE -> restores backing & drops patch.
    plat.protect_batch(
        space,
        &[(
            GuestRange::new(CODE_VA, PAGE),
            Prot::READ.union(Prot::WRITE),
        )],
    )
    .expect("protect_batch RW");
    assert_eq!(
        plat.debug_usertrap_stats(space).map(|s| s.patched_sites),
        Some(0)
    );

    // Batch-protect back to READ_EXEC -> guest still executes cleanly.
    plat.protect_batch(
        space,
        &[(GuestRange::new(CODE_VA, PAGE), Prot::READ.union(Prot::EXEC))],
    )
    .expect("protect_batch RX");
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(code_region.id).expect("free code");
    host.release_region(stack_region.id).expect("free stack");
}
