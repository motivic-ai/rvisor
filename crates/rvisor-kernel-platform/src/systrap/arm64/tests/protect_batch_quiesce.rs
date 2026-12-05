use std::sync::Arc;
use std::time::{Duration, Instant};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::Regs;
use rvisor_kernel_arch::arm64::ARM64_LAYOUT;
use rvisor_kernel_core::{
    Access, Exit, ExtentRun, GuestRange, Host, MapSource, Platform, PlatformError, Prot,
    VcpuConfig, VcpuId,
};

use super::super::super::SeccompTrapConfig;
use super::super::abi::PROTECT_BATCH_MAX;
use super::super::platform::SeccompTrapPlatform;
use super::{ARM64_GETPID_INSNS, assert_pid_fully_reaped};
use crate::host::{BackingRegistry, LinuxHost};

const PAGE_SIZE: u64 = 4096;
const CODE_VA: u64 = 0x0040_0000;
const DATA_VA: u64 = 0x0100_0000;

/// Encode a sequence of little-endian AArch64 instructions into bytes.
fn encode_insns(insns: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(insns.len() * 4);
    for &w in insns {
        out.extend_from_slice(&w.to_le_bytes());
    }
    out
}

/// Guest code: `str x1, [x0]; mov x8, #172; svc #0` (write to `[x0]`, then trap).
fn insns_write_and_trap() -> Vec<u8> {
    encode_insns(&[
        0xf900_0001, // str x1, [x0]
        0xd280_1588, // mov x8, #172 (getpid)
        0xd400_0001, // svc #0
    ])
}

/// Guest code: `ldr x1, [x0]; mov x8, #172; svc #0` (read from `[x0]`, then trap).
fn insns_read_and_trap() -> Vec<u8> {
    encode_insns(&[
        0xf940_0001, // ldr x1, [x0]
        0xd280_1588, // mov x8, #172 (getpid)
        0xd400_0001, // svc #0
    ])
}

/// Guest code: `b .` (infinite tight loop).
fn insns_spin_forever() -> Vec<u8> {
    encode_insns(&[0x1400_0000])
}

/// Hostile guest code (`#417`): writes `EXIT_SYSCALL` to `[x0 + 0x100]`
/// (`VcpuShm::sig_exit_kind`) and `STATE_STUB_EXIT (4)` to `[x0]`
/// (`VcpuShm::hdr.state`), tricking `Platform::run` into returning while the
/// guest thread keeps running and incrementing a counter at `[x2]`.
fn insns_forge_exit_and_keep_running() -> Vec<u8> {
    encode_insns(&[
        0x5280_0023, // mov w3, #1 (EXIT_SYSCALL)
        0xb901_0003, // str w3, [x0, #0x100]
        0x5280_0081, // mov w1, #4 (STATE_STUB_EXIT)
        0x889f_fc01, // stlr w1, [x0]
        0x9100_0484, // add x4, x4, #1
        0xf900_0044, // str x4, [x2]
        0x17ff_fffe, // b -8 (back to `add x4, x4, #1`)
    ])
}

fn new_host_and_platform(cfg: SeccompTrapConfig) -> (LinuxHost, SeccompTrapPlatform) {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat = SeccompTrapPlatform::with_registry_and_config(registry, cfg)
        .expect("arm64 systrap platform");
    (host, plat)
}

fn map_code_page(
    host: &LinuxHost,
    plat: &SeccompTrapPlatform,
    space: rvisor_kernel_core::SpaceId,
    va: u64,
    bytes: &[u8],
) -> rvisor_kernel_core::HostRegion {
    let region = host.alloc_backing(PAGE_SIZE as usize).expect("code region");
    // SAFETY: `region.base` is a newly allocated page owned by this test.
    unsafe {
        core::ptr::copy_nonoverlapping(bytes.as_ptr(), region.base as *mut u8, bytes.len());
    }
    plat.map(
        space,
        GuestRange::new(va, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: region.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code page");
    region
}

#[test]
fn protect_batch_empty_single_batch_and_multi_chunk() {
    let (host, plat) = new_host_and_platform(SeccompTrapConfig {
        stub_pool_size: 0,
        ..SeccompTrapConfig::default()
    });
    let space = plat.new_address_space().expect("new_address_space");
    let vcpu = plat
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu");

    // Empty batch on a valid space is a no-op.
    plat.protect_batch(space, &[]).expect("empty protect_batch");

    // Map write-probe code at CODE_VA and read-probe code at CODE_VA + PAGE_SIZE.
    let write_code = map_code_page(&host, &plat, space, CODE_VA, &insns_write_and_trap());
    let read_code = map_code_page(
        &host,
        &plat,
        space,
        CODE_VA + PAGE_SIZE,
        &insns_read_and_trap(),
    );

    // Map `PROTECT_BATCH_MAX + 32` pages (96 > 64) so `protect_batch` exercises
    // multi-chunk batching across more than one `CMD_MPROTECT_BATCH` RPC.
    let page_count = PROTECT_BATCH_MAX + 32;
    let total_bytes = (page_count as u64) * PAGE_SIZE;
    let data = host
        .alloc_backing(total_bytes as usize)
        .expect("data backing");
    plat.map(
        space,
        GuestRange::new(DATA_VA, total_bytes),
        MapSource::Extents(ExtentRun {
            region: data.id,
            offset: 0,
            len: total_bytes,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map data");

    // Verify RW works on first, middle, boundary, and last pages before downgrade.
    for idx in [
        0usize,
        63,
        PROTECT_BATCH_MAX - 1,
        PROTECT_BATCH_MAX,
        page_count - 1,
    ] {
        let mut regs = Regs::default();
        regs.pt.pc = CODE_VA;
        regs.pt.x[0] = DATA_VA + (idx as u64) * PAGE_SIZE;
        regs.pt.x[1] = 0x1111_0000 + idx as u64;
        assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    }

    // Batch-protect all 160 pages: even -> NONE, odd -> READ.
    let ops: Vec<(GuestRange, Prot)> = (0..page_count)
        .map(|i| {
            let va = DATA_VA + (i as u64) * PAGE_SIZE;
            let prot = if i % 2 == 0 { Prot::NONE } else { Prot::READ };
            (GuestRange::new(va, PAGE_SIZE), prot)
        })
        .collect();
    plat.protect_batch(space, &ops)
        .expect("multi-chunk protect_batch");

    // Odd pages (both first and second batch chunk) must allow read and fault write.
    for idx in [
        1usize,
        PROTECT_BATCH_MAX - 1,
        PROTECT_BATCH_MAX + 1,
        page_count - 1,
    ] {
        let va = DATA_VA + (idx as u64) * PAGE_SIZE;
        let mut regs = Regs::default();
        regs.pt.pc = CODE_VA + PAGE_SIZE;
        regs.pt.x[0] = va;
        assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));

        let mut regs = Regs::default();
        regs.pt.pc = CODE_VA;
        regs.pt.x[0] = va;
        regs.pt.x[1] = 0xdead_beef;
        assert_eq!(
            plat.run(vcpu, space, &mut regs),
            Ok(Exit::Fault {
                addr: va,
                access: Access::WRITE,
            })
        );
    }

    // Even pages must fault read under Prot::NONE.
    for idx in [0usize, PROTECT_BATCH_MAX, page_count - 2] {
        let va = DATA_VA + (idx as u64) * PAGE_SIZE;
        let mut regs = Regs::default();
        regs.pt.pc = CODE_VA + PAGE_SIZE;
        regs.pt.x[0] = va;
        assert_eq!(
            plat.run(vcpu, space, &mut regs),
            Ok(Exit::Fault {
                addr: va,
                access: Access::READ,
            })
        );
    }

    // Single-entry `protect_batch` restores page 0 to READ via the single-RPC fast path.
    plat.protect_batch(space, &[(GuestRange::new(DATA_VA, PAGE_SIZE), Prot::READ)])
        .expect("single-entry protect_batch");
    let mut regs = Regs::default();
    regs.pt.pc = CODE_VA + PAGE_SIZE;
    regs.pt.x[0] = DATA_VA;
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(data.id).expect("release data");
    host.release_region(read_code.id)
        .expect("release read_code");
    host.release_region(write_code.id)
        .expect("release write_code");
}

#[test]
fn protect_batch_invalid_range_rejects_without_partial_mutation() {
    let (host, plat) = new_host_and_platform(SeccompTrapConfig {
        stub_pool_size: 0,
        ..SeccompTrapConfig::default()
    });
    let space = plat.new_address_space().expect("new_address_space");
    let vcpu = plat
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu");

    let write_code = map_code_page(&host, &plat, space, CODE_VA, &insns_write_and_trap());
    let data = host.alloc_backing(PAGE_SIZE as usize).expect("data");
    plat.map(
        space,
        GuestRange::new(DATA_VA, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: data.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map data");

    // Second entry is unaligned -> must fail before touching entry 0.
    let err = plat.protect_batch(
        space,
        &[
            (GuestRange::new(DATA_VA, PAGE_SIZE), Prot::READ),
            (GuestRange::new(DATA_VA + 128, PAGE_SIZE), Prot::READ),
        ],
    );
    assert_eq!(err, Err(PlatformError::InvalidAddress));

    // Second entry hits `stub_reserved` -> must fail before touching entry 0.
    let err = plat.protect_batch(
        space,
        &[
            (GuestRange::new(DATA_VA, PAGE_SIZE), Prot::READ),
            (
                GuestRange::new(ARM64_LAYOUT.stub_reserved.start, PAGE_SIZE),
                Prot::READ,
            ),
        ],
    );
    assert_eq!(err, Err(PlatformError::InvalidAddress));

    // Entry 0 must still be writable!
    let mut regs = Regs::default();
    regs.pt.pc = CODE_VA;
    regs.pt.x[0] = DATA_VA;
    regs.pt.x[1] = 0xcafe_babe;
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(data.id).expect("release data");
    host.release_region(write_code.id)
        .expect("release write_code");
}

#[test]
fn quiesce_succeeds_on_idle_single_and_multi_vcpu_spaces_with_spin() {
    // Configure a 25 ms spin window with adaptive backoff disabled so honest vCPU
    // threads spin on `SlotRo::spin_hint` after exiting `run()`. `quiesce()` clears
    // `spin_hint = 0` so honest threads must drop into `FUTEX_WAIT` promptly.
    let (host, plat) = new_host_and_platform(SeccompTrapConfig {
        spin_ns: 25_000_000,
        adaptive: false,
        stub_pool_size: 0,
        ..SeccompTrapConfig::default()
    });
    let space = plat.new_address_space().expect("new_address_space");

    // Fresh space with `slot0_pending` (zero guest code executed) quiesces cleanly.
    plat.quiesce(space).expect("quiesce fresh space");

    let code = map_code_page(&host, &plat, space, CODE_VA, &ARM64_GETPID_INSNS);
    let vcpu1 = plat
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("vcpu1");
    let vcpu2 = plat
        .new_vcpu(&VcpuConfig {
            id: VcpuId(2),
            cpu_features: Default::default(),
        })
        .expect("vcpu2");

    // Single vCPU: run, immediately quiesce, verify it completes well before the 25 ms spin.
    let mut regs = Regs::default();
    regs.pt.pc = CODE_VA;
    assert_eq!(plat.run(vcpu1, space, &mut regs), Ok(Exit::Syscall));
    let t0 = Instant::now();
    plat.quiesce(space).expect("quiesce single vcpu");
    assert!(
        t0.elapsed() < Duration::from_millis(15),
        "quiesce waited out full 25 ms spin window ({:?}) instead of clearing spin_hint",
        t0.elapsed()
    );

    // Multi-vCPU: activate a second slot on the same space, then quiesce both (Pass 1 + Pass 2).
    let mut regs2 = Regs::default();
    regs2.pt.pc = CODE_VA;
    assert_eq!(plat.run(vcpu2, space, &mut regs2), Ok(Exit::Syscall));
    plat.quiesce(space).expect("quiesce two vcpus");

    // Both vCPUs must resume normally after `quiesce()`.
    regs.pt.pc = CODE_VA;
    regs2.pt.pc = CODE_VA;
    assert_eq!(plat.run(vcpu1, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(plat.run(vcpu2, space, &mut regs2), Ok(Exit::Syscall));

    plat.destroy_vcpu(vcpu2).expect("destroy vcpu2");
    plat.destroy_vcpu(vcpu1).expect("destroy vcpu1");
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(code.id).expect("release code");
}

#[test]
fn quiesce_returns_ebusy_while_vcpu_is_in_run() {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat = Arc::new(
        SeccompTrapPlatform::with_registry_and_config(
            registry,
            SeccompTrapConfig {
                stub_pool_size: 0,
                ..SeccompTrapConfig::default()
            },
        )
        .expect("platform"),
    );
    let space = plat.new_address_space().expect("space");
    let vcpu = plat
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("vcpu");

    let code = map_code_page(&host, &plat, space, CODE_VA, &insns_spin_forever());

    // Bind slot 0 first so `all_slots()` is non-empty before spawning the runner thread.
    let getpid = map_code_page(
        &host,
        &plat,
        space,
        CODE_VA + PAGE_SIZE,
        &ARM64_GETPID_INSNS,
    );
    let mut regs = Regs::default();
    regs.pt.pc = CODE_VA + PAGE_SIZE;
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));

    let plat_bg = Arc::clone(&plat);
    let handle = std::thread::spawn(move || {
        let mut r = Regs::default();
        r.pt.pc = CODE_VA;
        plat_bg.run(vcpu, space, &mut r)
    });

    // Wait until `quiesce()` observes `EBUSY` (slot.run held by `run()`).
    let start = Instant::now();
    loop {
        match plat.quiesce(space) {
            Err(PlatformError::Backend(e)) if e == Errno::EBUSY.raw() => break,
            Ok(()) if start.elapsed() < Duration::from_secs(2) => {
                std::thread::sleep(Duration::from_millis(1));
            }
            other => panic!("expected EBUSY while vCPU is in run(), got {other:?}"),
        }
    }

    plat.kick(vcpu).expect("kick");
    assert_eq!(handle.join().expect("join"), Ok(Exit::Kicked));
    plat.quiesce(space).expect("quiesce after kick");

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(getpid.id).expect("release getpid");
    host.release_region(code.id).expect("release code");
}

#[test]
fn quiesce_catches_hostile_guest_forging_state_stub_exit_and_kills_stub() {
    let (host, plat) = new_host_and_platform(SeccompTrapConfig {
        stub_pool_size: 0,
        ..SeccompTrapConfig::default()
    });
    let space = plat.new_address_space().expect("space");
    let stub_pid = plat.stub_pid(space).expect("stub_pid");
    let vcpu = plat
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("vcpu");

    let benign = map_code_page(&host, &plat, space, CODE_VA, &ARM64_GETPID_INSNS);
    let hostile = map_code_page(
        &host,
        &plat,
        space,
        CODE_VA + PAGE_SIZE,
        &insns_forge_exit_and_keep_running(),
    );
    let counter = host.alloc_backing(PAGE_SIZE as usize).expect("counter");
    plat.map(
        space,
        GuestRange::new(DATA_VA, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region: counter.id,
            offset: 0,
            len: PAGE_SIZE,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map counter");

    // Step 1: Run a benign trap so slot 0 is bound and we can inspect `slot_shm_addr`.
    let mut regs = Regs::default();
    regs.pt.pc = CODE_VA;
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    let slot_layout = plat.debug_vcpu_slot(space, vcpu).expect("vcpu slot layout");

    // Step 2: Run the hostile guest that forges `STATE_STUB_EXIT` in RW `VcpuShm`
    // and keeps spinning + incrementing the shared memory counter at `DATA_VA`.
    let mut regs = Regs::default();
    regs.pt.pc = CODE_VA + PAGE_SIZE;
    regs.pt.x[0] = slot_layout.shm_addr;
    regs.pt.x[2] = DATA_VA;
    regs.pt.x[4] = 0;
    assert_eq!(
        plat.run(vcpu, space, &mut regs),
        Ok(Exit::Syscall),
        "forged STATE_STUB_EXIT should make run() return without proving quiescence"
    );

    // Step 3: `quiesce()` MUST detect via `/proc/<tid>/{status,syscall}` that the
    // vCPU thread is NOT blocked in `FUTEX_WAIT`, fail closed with `EIO`, and kill
    // + reap the compromised stub process.
    let err = plat.quiesce(space);
    assert_eq!(err, Err(PlatformError::Backend(Errno::EIO.raw())));
    assert_pid_fully_reaped(stub_pid);

    // Confirm the counter is no longer advancing after `quiesce()` killed the stub.
    // SAFETY: `counter.base` is an aligned backing page mapped RW for the test's lifetime.
    let after_kill_1 = unsafe { core::ptr::read_volatile(counter.base as *const u64) };
    assert!(
        after_kill_1 > 0,
        "hostile guest should have kept running and incremented the counter before quiesce killed it"
    );
    std::thread::sleep(Duration::from_millis(5));
    // SAFETY: `counter.base` remains mapped until `release_region`.
    let after_kill_2 = unsafe { core::ptr::read_volatile(counter.base as *const u64) };
    assert_eq!(
        after_kill_1, after_kill_2,
        "guest memory counter must stop advancing after fail-closed quiesce"
    );

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space)
        .expect("destroy_address_space");
    host.release_region(counter.id).expect("release counter");
    host.release_region(hostile.id).expect("release hostile");
    host.release_region(benign.id).expect("release benign");
}
