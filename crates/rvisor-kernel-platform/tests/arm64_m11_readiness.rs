//! Permanent arm64 M11 live-migration readiness integration tests.
//!
//! Validates the platform-layer invariants required by cross-host live migration on arm64
//! (`SeccompTrapPlatform` and cross-backend `SeccompTrapPlatform` -> `PtracePlatform`):
//!
//! 1. Multi-round write-protect pre-copy convergence (`512 -> 64 -> 4 -> 0` dirty pages across
//!    a 2 MiB guest region) using `Platform::protect(..., Prot::READ)` + `precise_fault_access`
//!    (`Exit::Fault { access: Access::WRITE }` for stores and `DC ZVA`, zero spurious faults on
//!    reads or EL0 `DC CVAU` cache maintenance), followed by stop-the-world state capture and
//!    destination resume verifying byte-for-byte 2 MiB memory identity, `tpidr_el0` TLS, and
//!    528-byte FPSIMD `FpState` across both same-backend and cross-backend restores.
//! 2. Cross-host arm64 `CpuFeatures` compatibility & refusal matrix (Graviton2/baseline ->
//!    Neoverse-V1 -> Neoverse-V2 upgrades, single-feature downgrade refusals, exact `dczid_el0`
//!    and `ctr_el0` geometry mismatch refusals, stateless `guest_view()` masking, and
//!    `arm64_ami_cpu_caps_mask` monotonicity).
//! 3. `arm64_host_info()` / `host_cpu_features()` / `arm64_ami_cpu_caps_mask()` self-consistency
//!    and cross-backend `PlatformCaps` + `ARM64_LAYOUT` + `DEFAULT_FP_LAYOUT` parity.
//! 4. End-to-end arm64 vDSO `clock_gettime` monotonicity across `VvarUpdater` bracketed host
//!    calibration, `freeze_for_snapshot_from_host`, and destination `from_restored_raw` +
//!    re-calibration into a fresh address space.

#![cfg(all(target_os = "linux", target_arch = "aarch64"))]

use rvisor_kernel_arch::Arch;
use rvisor_kernel_arch::arm64::{
    ARM64_LAYOUT, Arm64, CpuFeatures, DEFAULT_FP_LAYOUT, FpState, PAGE_SIZE, hwcap, hwcap2,
};
use rvisor_kernel_core::{
    Access, Exit, ExtentRun, GuestRange, Host, MapSource, Platform, Prot, RegionId, SpaceId,
    VcpuConfig,
};
use rvisor_kernel_platform::vdso::arm64::{
    ARM64_VDSO_PAGE, SYM_CLOCK_GETTIME, build_arm64_vdso_image, install_arm64_vdso,
};
use rvisor_kernel_platform::vdso::{VvarData, VvarUpdater, lookup_vdso_symbol};
use rvisor_kernel_platform::{
    LinuxHost, PtracePlatform, SeccompTrapPlatform, arm64_ami_cpu_caps_mask, arm64_host_info,
    guest_pac_keys_disabled, host_cpu_features,
};

const CODE_VA: u64 = 0x0020_0000;
const STACK_VA: u64 = 0x0021_0000;
const DATA_VA: u64 = 0x0040_0000;
const REGION_PAGES: usize = 512;
const REGION_BYTES: usize = REGION_PAGES * PAGE_SIZE as usize; // 2 MiB

// Guest payload 1: dirty `x1` pages starting at `x0` with byte stride `x2`, stamping
// `(x3 | page_idx)` at offset 0 and offset 4088 of each dirtied page.
// Optional probes before the loop:
// - if `x4 != 0`: `ldr x9, [x4]` then `dc cvau, x4` (read + cache maintenance on a `Prot::READ`
//   page must NOT trigger a write fault).
// - if `x5 != 0`: `dc zva, x5` (zeroing a cache line on a `Prot::READ` page MUST trap as
//   `Access::WRITE`).
const PRECOPY_DIRTY_PAYLOAD: [u32; 16] = [
    0xB400_0064, // cbz x4, +12 (skip ldr + dc cvau)
    0xF940_0089, // ldr x9, [x4]
    0xD50B_7B24, // dc cvau, x4
    0xB400_0045, // cbz x5, +8 (skip dc zva)
    0xD50B_7425, // dc zva, x5
    0xD280_0009, // mov x9, #0               (i = 0)
    0xAA00_03EA, // mov x10, x0              (ptr = base)
    // loop:
    0xEB01_013F, // cmp x9, x1
    0x5400_00E2, // b.hs +28                 (done)
    0xAA09_006B, // orr x11, x3, x9          (val = round_tag | i)
    0xF900_014B, // str x11, [x10]           (first qword of page)
    0xF907_FD4B, // str x11, [x10, #4088]    (last qword of page)
    0x8B02_014A, // add x10, x10, x2         (ptr += stride)
    0x9100_0529, // add x9, x9, #1           (i += 1)
    0x17FF_FFF9, // b -28                    (loop)
    // done:
    0xD400_0001, // svc #0
];

// Guest payload 2: run after migration/restore on the destination space.
// Inputs:
// - `x0`: base guest VA of the 2 MiB region
// - `x1`: number of u64 words (`REGION_BYTES / 8`)
// Outputs (on `Exit::Syscall`):
// - `x10`: 64-bit checksum over all `x1` qwords (`acc = (acc ^ w).rotate_right(7).wrapping_add(1)`)
// - `x12`: live `tpidr_el0`
// - `x13`, `x14`: live `v0.d[0]`, `v0.d[1]`
// - `x15`, `x16`: live `v31.d[0]`, `v31.d[1]`
const VERIFY_RESUME_PAYLOAD: [u32; 16] = [
    0xD280_000A, // mov x10, #0              (acc = 0)
    0xD280_0009, // mov x9, #0               (i = 0)
    // loop:
    0xEB01_013F, // cmp x9, x1
    0x5400_00E2, // b.hs +28                 (done)
    0xF869_780B, // ldr x11, [x0, x9, lsl #3]
    0xCA0B_014A, // eor x10, x10, x11
    0x93CA_1D4A, // ror x10, x10, #7
    0x9100_054A, // add x10, x10, #1
    0x9100_0529, // add x9, x9, #1
    0x17FF_FFF9, // b -28                    (loop)
    // done:
    0xD53B_D04C, // mrs x12, tpidr_el0
    0x4E08_3C0D, // umov x13, v0.d[0]
    0x4E18_3C0E, // umov x14, v0.d[1]
    0x4E08_3FEF, // umov x15, v31.d[0]
    0x4E18_3FF0, // umov x16, v31.d[1]
    0xD400_0001, // svc #0
];

// Guest payload 3: invoke the mapped arm64 vDSO function pointer in `x3` with `(x0, x1)` and trap.
const CALL_VDSO_PAYLOAD: [u32; 2] = [
    0xD63F_0060, // blr x3
    0xD400_0001, // svc #0
];

fn map_region(
    plat: &dyn Platform,
    space: SpaceId,
    va: u64,
    region: RegionId,
    offset: u64,
    len: u64,
    prot: Prot,
) {
    let src = MapSource::Extents(ExtentRun {
        region,
        offset,
        len,
    });
    plat.map(space, GuestRange::new(va, len), src, prot)
        .expect("platform map");
}

fn write_insns(base: usize, byte_offset: usize, insns: &[u32]) {
    for (i, &w) in insns.iter().enumerate() {
        // SAFETY: callers pass a valid writable backing region large enough for `insns`.
        unsafe {
            ((base + byte_offset) as *mut u32).add(i).write_volatile(w);
        }
    }
}

fn host_checksum_u64s(bytes: &[u8]) -> u64 {
    let (chunks, rem) = bytes.as_chunks::<8>();
    assert!(rem.is_empty());
    let mut acc = 0u64;
    for chunk in chunks {
        let w = u64::from_le_bytes(*chunk);
        acc = (acc ^ w).rotate_right(7).wrapping_add(1);
    }
    acc
}

/// Multi-round arm64 write-protect pre-copy convergence (`512 -> 64 -> 4 -> 0` dirty pages across
/// a 2 MiB backing region) on `SeccompTrapPlatform`, followed by stop-the-world state capture and
/// destination resume on both `SeccompTrapPlatform` (same-backend) and `PtracePlatform`
/// (cross-backend).
#[test]
fn arm64_m11_precopy_dirty_convergence_and_destination_resume() {
    let host = LinuxHost::new();
    let src_plat = SeccompTrapPlatform::new().expect("source SeccompTrapPlatform");
    assert!(
        src_plat.caps().precise_fault_access,
        "arm64 SeccompTrapPlatform must report precise fault access for write-protect pre-copy"
    );

    let src_space = src_plat.new_address_space().expect("source space");
    let src_vcpu = src_plat
        .new_vcpu(&VcpuConfig::default())
        .expect("source vcpu");

    let code_stack = host
        .alloc_backing(2 * PAGE_SIZE as usize)
        .expect("alloc code/stack");
    let data_mem = host.alloc_backing(REGION_BYTES).expect("alloc 2 MiB data");
    write_insns(code_stack.base, 0x000, &PRECOPY_DIRTY_PAYLOAD);
    write_insns(code_stack.base, 0x100, &VERIFY_RESUME_PAYLOAD);

    map_region(
        &src_plat,
        src_space,
        CODE_VA,
        code_stack.id,
        0,
        PAGE_SIZE,
        Prot::READ.union(Prot::EXEC),
    );
    map_region(
        &src_plat,
        src_space,
        STACK_VA,
        code_stack.id,
        PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    );
    map_region(
        &src_plat,
        src_space,
        DATA_VA,
        data_mem.id,
        0,
        REGION_BYTES as u64,
        Prot::READ,
    );

    // Seed distinctive TLS (`tpidr_el0`) and 528-byte FPSIMD state before pre-copy begins.
    let expected_tls: u64 = 0x0000_7E00_CAFE_BABE;
    let mut expected_fp = FpState::default();
    for (i, reg) in expected_fp.vregs.iter_mut().enumerate() {
        let idx = i as u64;
        *reg = [
            0x1111_0000_0000_0000u64 | (idx << 32) | 0xA5A5_5A5A,
            0x2222_0000_0000_0000u64 | (idx << 32) | 0xDEAD_BEEF,
        ];
    }
    expected_fp.fpcr = 0x0040_0000;
    expected_fp.fpsr = 0x0000_0010;
    src_plat
        .set_fp_state(src_vcpu, &expected_fp.to_le_bytes())
        .expect("set source fp state");

    // Destination shadow buffer updated exclusively from pages caught dirty in each round.
    let mut shadow = vec![0u8; REGION_BYTES];

    // Pre-copy rounds:
    //   Round 1: dirty all 512 pages (stride 1 page)
    //   Round 2: read + `DC CVAU` on untouched page 1 (must NOT fault), optional `DC ZVA` on
    //            page 3 when the host supports EL0 `DC ZVA` within one 4 KiB page (MUST fault
    //            as `Access::WRITE`), plus dirty 64 strided pages (stride 8 -> indices
    //            0, 8, 16, ..., 504). Total unique dirty pages = 65 (or 64 without DC ZVA).
    //   Round 3: dirty 4 pages (stride 128 -> indices 0, 128, 256, 384)
    //   Round 4 (stop-the-world): 0 writes -> must converge to 0 dirty pages!
    let dczva_supported = arm64_host_info()
        .dczid_block_bytes
        .is_some_and(|b| b <= PAGE_SIZE as u32);
    let (zva_probe, round2_expected_dirty) = if dczva_supported {
        (DATA_VA + 3 * PAGE_SIZE, 65)
    } else {
        (0, 64)
    };
    let rounds: &[(usize, u64, u64, u64, u64, usize)] = &[
        (512, PAGE_SIZE, 1u64 << 32, 0, 0, 512),
        (
            64,
            8 * PAGE_SIZE,
            2u64 << 32,
            DATA_VA + PAGE_SIZE, // page 1: read + DC CVAU only (no write fault)
            zva_probe,           // page 3: DC ZVA (must fault as Access::WRITE when enabled)
            round2_expected_dirty,
        ),
        (4, 128 * PAGE_SIZE, 3u64 << 32, 0, 0, 4),
        (0, PAGE_SIZE, 4u64 << 32, 0, 0, 0),
    ];

    let mut captured_regs = Arm64::init_user_regs(CODE_VA, STACK_VA + PAGE_SIZE);
    for (round_idx, &(count, stride, tag, ro_probe, zva_probe, expected_dirty)) in
        rounds.iter().enumerate()
    {
        // Re-arm write protection over the entire 2 MiB region at the start of each round.
        src_plat
            .protect(
                src_space,
                GuestRange::new(DATA_VA, REGION_BYTES as u64),
                Prot::READ,
            )
            .expect("write-protect 2 MiB region");

        let mut dirty_pages = vec![false; REGION_PAGES];
        let mut dirty_count = 0usize;

        let mut regs = Arm64::init_user_regs(CODE_VA, STACK_VA + PAGE_SIZE);
        regs.tpidr_el0 = expected_tls;
        regs.pt.x[0] = DATA_VA;
        regs.pt.x[1] = count as u64;
        regs.pt.x[2] = stride;
        regs.pt.x[3] = tag;
        regs.pt.x[4] = ro_probe;
        regs.pt.x[5] = zva_probe;

        loop {
            match src_plat.run(src_vcpu, src_space, &mut regs).expect("run") {
                Exit::Syscall => break,
                Exit::Fault { addr, access } => {
                    assert_eq!(
                        access,
                        Access::WRITE,
                        "round {}: expected precise Access::WRITE fault at {addr:#x}, got {access:?}",
                        round_idx + 1
                    );
                    assert!(
                        (DATA_VA..DATA_VA + REGION_BYTES as u64).contains(&addr),
                        "round {}: unexpected fault address {addr:#x}",
                        round_idx + 1
                    );
                    let page_idx = ((addr - DATA_VA) / PAGE_SIZE) as usize;
                    assert!(
                        !dirty_pages[page_idx],
                        "round {}: duplicate write fault on already-writable page {page_idx}",
                        round_idx + 1
                    );
                    dirty_pages[page_idx] = true;
                    dirty_count += 1;
                    src_plat
                        .protect(
                            src_space,
                            GuestRange::new(DATA_VA + (page_idx as u64) * PAGE_SIZE, PAGE_SIZE),
                            Prot::READ.union(Prot::WRITE),
                        )
                        .expect("unprotect dirtied page");
                }
                other => panic!("round {}: unexpected exit {other:?}", round_idx + 1),
            }
        }

        assert_eq!(
            dirty_count,
            expected_dirty,
            "round {}: pre-copy dirty page count mismatch",
            round_idx + 1
        );
        if ro_probe != 0 {
            let ro_page = ((ro_probe - DATA_VA) / PAGE_SIZE) as usize;
            assert!(
                !dirty_pages[ro_page],
                "round {}: read + DC CVAU on Prot::READ page {ro_page} must not mark it dirty",
                round_idx + 1
            );
        }
        if zva_probe != 0 {
            let zva_page = ((zva_probe - DATA_VA) / PAGE_SIZE) as usize;
            assert!(
                dirty_pages[zva_page],
                "round {}: DC ZVA on Prot::READ page {zva_page} must fault as Access::WRITE",
                round_idx + 1
            );
        }

        // Copy ONLY the pages flagged dirty in this round into the destination shadow buffer.
        for (page_idx, &is_dirty) in dirty_pages.iter().enumerate() {
            if is_dirty {
                let off = page_idx * PAGE_SIZE as usize;
                // SAFETY: `data_mem.base` covers `REGION_BYTES` of live shared backing memory.
                let src_slice = unsafe {
                    std::slice::from_raw_parts(
                        (data_mem.base + off) as *const u8,
                        PAGE_SIZE as usize,
                    )
                };
                shadow[off..off + PAGE_SIZE as usize].copy_from_slice(src_slice);
            }
        }
        captured_regs = regs;
    }

    // Verify stop-the-world shadow buffer matches the live 2 MiB source region byte-for-byte.
    // SAFETY: `data_mem.base` is live and guest vCPU is stopped.
    let live_src_bytes =
        unsafe { std::slice::from_raw_parts(data_mem.base as *const u8, REGION_BYTES) };
    assert_eq!(
        shadow.as_slice(),
        live_src_bytes,
        "incremental pre-copy shadow buffer diverged from source memory"
    );
    let expected_checksum = host_checksum_u64s(&shadow);
    assert_ne!(expected_checksum, 0);

    // Capture full FPSIMD state from source vCPU and tear down source space.
    let mut captured_fp_bytes = [0u8; FpState::SIZE];
    src_plat
        .get_fp_state(src_vcpu, &mut captured_fp_bytes)
        .expect("get source fp state");
    assert_eq!(captured_fp_bytes, expected_fp.to_le_bytes());
    assert_eq!(captured_regs.tpidr_el0, expected_tls);

    src_plat
        .destroy_vcpu(src_vcpu)
        .expect("destroy source vcpu");
    src_plat
        .destroy_address_space(src_space)
        .expect("destroy source space");
    host.release_region(data_mem.id).expect("release src data");
    host.release_region(code_stack.id)
        .expect("release src code/stack");

    // Restore and resume on BOTH destination backends:
    //   1. `SeccompTrapPlatform` -> `SeccompTrapPlatform` (standard arm64 live migration)
    //   2. `SeccompTrapPlatform` -> `PtracePlatform` (cross-backend portability)
    let destinations: Vec<(&'static str, Box<dyn Platform>)> = vec![
        (
            "systrap",
            Box::new(SeccompTrapPlatform::new().expect("dest SeccompTrapPlatform")),
        ),
        (
            "ptrace",
            Box::new(PtracePlatform::new().expect("dest PtracePlatform")),
        ),
    ];

    for (dest_name, dest_plat) in destinations {
        let dest_space = dest_plat.new_address_space().expect("dest space");
        let dest_vcpu = dest_plat
            .new_vcpu(&VcpuConfig::default())
            .expect("dest vcpu");
        let dest_code_stack = host
            .alloc_backing(2 * PAGE_SIZE as usize)
            .expect("dest code/stack");
        let dest_data = host.alloc_backing(REGION_BYTES).expect("dest 2 MiB data");

        write_insns(dest_code_stack.base, 0x100, &VERIFY_RESUME_PAYLOAD);
        // SAFETY: `dest_data.base` is a fresh writable 2 MiB mapping.
        unsafe {
            std::ptr::copy_nonoverlapping(shadow.as_ptr(), dest_data.base as *mut u8, REGION_BYTES);
        }

        map_region(
            dest_plat.as_ref(),
            dest_space,
            CODE_VA,
            dest_code_stack.id,
            0,
            PAGE_SIZE,
            Prot::READ.union(Prot::EXEC),
        );
        map_region(
            dest_plat.as_ref(),
            dest_space,
            STACK_VA,
            dest_code_stack.id,
            PAGE_SIZE,
            PAGE_SIZE,
            Prot::READ.union(Prot::WRITE),
        );
        map_region(
            dest_plat.as_ref(),
            dest_space,
            DATA_VA,
            dest_data.id,
            0,
            REGION_BYTES as u64,
            Prot::READ.union(Prot::WRITE),
        );

        dest_plat
            .set_fp_state(dest_vcpu, &captured_fp_bytes)
            .expect("restore dest fp state");

        let mut resume_regs = Arm64::init_user_regs(CODE_VA + 0x100, STACK_VA + PAGE_SIZE);
        resume_regs.tpidr_el0 = captured_regs.tpidr_el0;
        resume_regs.pt.x[0] = DATA_VA;
        resume_regs.pt.x[1] = (REGION_BYTES / 8) as u64;

        let exit = dest_plat
            .run(dest_vcpu, dest_space, &mut resume_regs)
            .expect("run dest verify");
        assert_eq!(exit, Exit::Syscall, "{dest_name}: expected syscall exit");
        assert_eq!(
            resume_regs.pt.x[10], expected_checksum,
            "{dest_name}: destination 2 MiB guest checksum mismatch"
        );
        assert_eq!(
            resume_regs.pt.x[12], expected_tls,
            "{dest_name}: restored tpidr_el0 mismatch"
        );
        assert_eq!(
            [resume_regs.pt.x[13], resume_regs.pt.x[14]],
            expected_fp.vregs[0],
            "{dest_name}: restored v0 FPSIMD lanes mismatch"
        );
        assert_eq!(
            [resume_regs.pt.x[15], resume_regs.pt.x[16]],
            expected_fp.vregs[31],
            "{dest_name}: restored v31 FPSIMD lanes mismatch"
        );

        let mut dest_fp_out = [0u8; FpState::SIZE];
        dest_plat
            .get_fp_state(dest_vcpu, &mut dest_fp_out)
            .expect("read back dest fp state");
        assert_eq!(
            dest_fp_out, captured_fp_bytes,
            "{dest_name}: full 528-byte FpState mismatch after destination resume"
        );

        dest_plat
            .destroy_vcpu(dest_vcpu)
            .expect("destroy dest vcpu");
        dest_plat
            .destroy_address_space(dest_space)
            .expect("destroy dest space");
        host.release_region(dest_data.id)
            .expect("release dest data");
        host.release_region(dest_code_stack.id)
            .expect("release dest code/stack");
    }
}

/// Cross-host arm64 `CpuFeatures` live-migration compatibility and refusal matrix:
/// - `guest_view()` strips every non-portable/stateful host extension (SVE, SVE2, PACA, PACG,
///   CPUID, BTI, MTE, SME, MOPS, RNG, SSBS, SB) while preserving stateless `GUEST` bits and
///   exact non-zero `dczid_el0` / `ctr_el0` geometry.
/// - Fleet upgrades (baseline ARMv8.0 -> Neoverse-V1 -> Neoverse-V2) succeed and preserve
///   `arm64_ami_cpu_caps_mask` monotonicity.
/// - Every single-feature downgrade, non-zero `dczid_el0` mismatch (64 B vs 128 B `DC ZVA`), and
///   non-zero `ctr_el0` mismatch (`DminLine`/`IminLine`) is refused.
#[test]
fn arm64_m11_cross_host_cpu_feature_compatibility_and_refusal_matrix() {
    let ctr_64b = 0x8444_C004u32; // DminLine=4 (64B), IminLine=4 (64B)
    let ctr_128b = 0x8445_C004u32; // DminLine=5 (128B)
    let dczid_64b = 0x0000_0004u32; // BS=4 -> 64B DC ZVA
    let dczid_128b = 0x0000_0005u32; // BS=5 -> 128B DC ZVA

    let baseline = CpuFeatures {
        hwcap: hwcap::FP
            | hwcap::ASIMD
            | hwcap::AES
            | hwcap::PMULL
            | hwcap::SHA1
            | hwcap::SHA2
            | hwcap::CRC32,
        hwcap2: 0,
        dczid_el0: dczid_64b,
        ctr_el0: ctr_64b,
        ..CpuFeatures::default()
    };

    let neoverse_v1 = CpuFeatures {
        hwcap: baseline.hwcap
            | hwcap::ATOMICS
            | hwcap::FPHP
            | hwcap::ASIMDHP
            | hwcap::ASIMDRDM
            | hwcap::LRCPC
            | hwcap::DCPOP
            | hwcap::SHA3
            | hwcap::ASIMDDP
            | hwcap::SHA512
            | hwcap::SVE
            | hwcap::CPUID
            | hwcap::PACA
            | hwcap::PACG
            | hwcap::SSBS
            | hwcap::SB,
        hwcap2: hwcap2::DCPODP | hwcap2::FLAGM2 | hwcap2::FRINT | hwcap2::I8MM | hwcap2::BF16,
        dczid_el0: dczid_64b,
        ctr_el0: ctr_64b,
        ..CpuFeatures::default()
    };

    let neoverse_v2 = CpuFeatures {
        hwcap: neoverse_v1.hwcap | hwcap::JSCVT | hwcap::FCMA | hwcap::ILRCPC | hwcap::FLAGM,
        hwcap2: neoverse_v1.hwcap2
            | hwcap2::DGH
            | hwcap2::SVE2
            | hwcap2::BTI
            | hwcap2::MTE
            | hwcap2::SME
            | hwcap2::MOPS
            | hwcap2::RNG,
        dczid_el0: dczid_64b,
        ctr_el0: ctr_64b,
        ..CpuFeatures::default()
    };

    // 1. `guest_view()` strips stateful/non-portable extensions and retains geometry.
    let v1_guest = neoverse_v1.guest_view();
    let v2_guest = neoverse_v2.guest_view();
    for g in [v1_guest, v2_guest] {
        assert_eq!(g.hwcap & !hwcap::GUEST, 0, "non-guest hwcap leaked");
        assert_eq!(g.hwcap2 & !hwcap2::GUEST, 0, "non-guest hwcap2 leaked");
        assert_eq!(
            g.hwcap & (hwcap::SVE | hwcap::PACA | hwcap::PACG | hwcap::CPUID),
            0
        );
        assert_eq!(
            g.hwcap2
                & (hwcap2::SVE2
                    | hwcap2::BTI
                    | hwcap2::MTE
                    | hwcap2::SME
                    | hwcap2::MOPS
                    | hwcap2::RNG),
            0
        );
        assert_eq!(g.dczid_el0, dczid_64b);
        assert_eq!(g.ctr_el0, ctr_64b);
    }

    // 2. Fleet upgrades succeed (both raw host views and guest views) and AMI masks are monotone.
    assert!(neoverse_v1.is_superset_of(&baseline.guest_view()));
    assert!(neoverse_v2.is_superset_of(&baseline.guest_view()));
    assert!(neoverse_v2.is_superset_of(&v1_guest));
    assert!(neoverse_v1.is_superset_of(&v1_guest));
    assert!(neoverse_v2.is_superset_of(&v2_guest));

    let mask_base = arm64_ami_cpu_caps_mask(&baseline);
    let mask_v1 = arm64_ami_cpu_caps_mask(&neoverse_v1);
    let mask_v2 = arm64_ami_cpu_caps_mask(&neoverse_v2);
    assert_eq!(
        mask_v1 & mask_base,
        mask_base,
        "v1 AMI mask must cover baseline"
    );
    assert_eq!(mask_v2 & mask_v1, mask_v1, "v2 AMI mask must cover v1");

    // 3. Downgrades are refused.
    assert!(
        !baseline.is_superset_of(&v1_guest),
        "baseline must reject Neoverse-V1 guest"
    );
    assert!(
        !neoverse_v1.is_superset_of(&v2_guest),
        "Neoverse-V1 must reject Neoverse-V2 guest"
    );

    // 4. Every individual missing stateless feature bit in `hwcap` or `hwcap2` is refused.
    let single_hwcap_bits = [
        hwcap::CRC32,
        hwcap::AES,
        hwcap::PMULL,
        hwcap::SHA1,
        hwcap::SHA2,
        hwcap::ATOMICS,
        hwcap::SHA3,
        hwcap::SHA512,
        hwcap::ASIMDDP,
        hwcap::LRCPC,
        hwcap::DCPOP,
        hwcap::FLAGM,
    ];
    for bit in single_hwcap_bits {
        let mut weakened = neoverse_v2;
        weakened.hwcap &= !bit;
        assert!(
            !weakened.is_superset_of(&v2_guest),
            "missing hwcap bit {bit:#x} must be refused"
        );
    }
    let single_hwcap2_bits = [
        hwcap2::DCPODP,
        hwcap2::FLAGM2,
        hwcap2::FRINT,
        hwcap2::I8MM,
        hwcap2::BF16,
        hwcap2::DGH,
    ];
    for bit in single_hwcap2_bits {
        let mut weakened = neoverse_v2;
        weakened.hwcap2 &= !bit;
        assert!(
            !weakened.is_superset_of(&v2_guest),
            "missing hwcap2 bit {bit:#x} must be refused"
        );
    }

    // 5. Exact cache/DC-ZVA geometry mismatches are refused (even with identical ISA bits).
    let mut diff_dczid = neoverse_v1;
    diff_dczid.dczid_el0 = dczid_128b;
    assert!(
        !diff_dczid.is_superset_of(&v1_guest),
        "dczid_el0 128B vs 64B mismatch must be refused"
    );

    let mut diff_ctr = neoverse_v1;
    diff_ctr.ctr_el0 = ctr_128b;
    assert!(
        !diff_ctr.is_superset_of(&v1_guest),
        "ctr_el0 DminLine mismatch must be refused"
    );

    // 6. Live host self-consistency: this host is always a superset of its own `guest_view()`.
    let live = host_cpu_features();
    assert!(
        live.is_superset_of(&live.guest_view()),
        "live arm64 host must accept its own guest_view()"
    );
}

/// Validates `arm64_host_info()` self-consistency and cross-backend `PlatformCaps`,
/// `DEFAULT_FP_LAYOUT`, and `ARM64_LAYOUT` (Rule H2) invariants across `SeccompTrapPlatform` and
/// `PtracePlatform`.
#[test]
fn arm64_m11_host_info_and_cross_backend_caps_consistency() {
    let info = arm64_host_info();
    assert_eq!(info.features, host_cpu_features());
    assert_eq!(info.guest_view, info.features.guest_view());
    assert_eq!(info.pac_keys_disabled, guest_pac_keys_disabled());
    assert!(
        info.pac_keys_disabled,
        "guest PAC keys must be disabled for portable snapshots"
    );
    assert_eq!(
        info.ami_cpu_caps_mask,
        arm64_ami_cpu_caps_mask(&info.features)
    );
    assert!(
        info.page_size_bytes.is_power_of_two() && info.page_size_bytes >= PAGE_SIZE as u32,
        "unexpected host page size {}",
        info.page_size_bytes
    );

    let systrap = SeccompTrapPlatform::new().expect("SeccompTrapPlatform");
    let ptrace = PtracePlatform::new().expect("PtracePlatform");

    let sc = systrap.caps();
    let pc = ptrace.caps();

    // Common portable guarantees shared across both arm64 backends.
    for (name, caps) in [("systrap", sc), ("ptrace", pc)] {
        assert!(caps.vcpu_thread_movable, "{name}: vcpu_thread_movable");
        assert!(caps.device_mapping, "{name}: device_mapping");
        assert!(!caps.cpu_feature_masking, "{name}: cpu_feature_masking");
        assert!(!caps.native_dirty_tracking, "{name}: native_dirty_tracking");
    }
    assert!(
        sc.precise_fault_access,
        "systrap reports ESR_EL1 fault access"
    );
    assert!(!pc.precise_fault_access, "ptrace reports Access::UNKNOWN");

    // Both backends share the exact same 528-byte FPSIMD layout and Rule H2 layout.
    assert_eq!(DEFAULT_FP_LAYOUT.size, FpState::SIZE as u32);
    assert_eq!(DEFAULT_FP_LAYOUT.size, 528);
    assert_eq!(ARM64_LAYOUT.vdso_reserved.end, 0x0000_7F00_0000_0000);
    assert!(
        ARM64_LAYOUT
            .user_mappable
            .contains_range(DATA_VA, REGION_BYTES as u64)
    );
}

/// End-to-end arm64 guest vDSO `clock_gettime` monotonicity across `#1050` bracketed host
/// calibration, `VvarUpdater::freeze_for_snapshot_from_host`, and destination
/// `VvarUpdater::from_restored_raw` + fresh host re-calibration in a new address space.
#[test]
fn arm64_m11_vdso_bracketed_calibration_and_cross_host_monotonicity() {
    const CLOCK_MONOTONIC: u64 = 1;
    const CLOCK_REALTIME: u64 = 0;

    let host = LinuxHost::new();
    let plat = SeccompTrapPlatform::new().expect("SeccompTrapPlatform");
    let img = build_arm64_vdso_image();
    let cg_off =
        lookup_vdso_symbol(&img, SYM_CLOCK_GETTIME).expect("__kernel_clock_gettime symbol");
    let cg_va = ARM64_VDSO_PAGE + cg_off;

    // Helper to execute guest vDSO `clock_gettime(clk_id, ts_va)` and return nanoseconds.
    let read_guest_clock = |plat: &SeccompTrapPlatform,
                            space: SpaceId,
                            vcpu: rvisor_kernel_core::VcpuId,
                            ts_host: usize,
                            ts_va: u64,
                            clk_id: u64|
     -> u64 {
        let mut regs = Arm64::init_user_regs(CODE_VA, STACK_VA + PAGE_SIZE);
        regs.pt.x[0] = clk_id;
        regs.pt.x[1] = ts_va;
        regs.pt.x[3] = cg_va;
        let exit = plat.run(vcpu, space, &mut regs).expect("run vDSO");
        assert_eq!(
            exit,
            Exit::Syscall,
            "vDSO clock_gettime should return without trapping"
        );
        assert_eq!(regs.pt.x[0], 0, "clock_gettime returned error");
        // SAFETY: `ts_host` points to a mapped writable page with 16-byte `struct timespec`.
        let sec = unsafe { (ts_host as *const i64).read_volatile() };
        let nsec = unsafe { (ts_host as *const i64).add(1).read_volatile() };
        assert!(
            sec >= 0 && (0..1_000_000_000).contains(&nsec),
            "invalid timespec ({sec}, {nsec})"
        );
        (sec as u64) * 1_000_000_000 + (nsec as u64)
    };

    // 1. Source address space: install vDSO, run bracketed host calibration, read clocks.
    let src_space = plat.new_address_space().expect("src space");
    let src_vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("src vcpu");
    let src_mem = host
        .alloc_backing(3 * PAGE_SIZE as usize)
        .expect("src code/stack/ts");
    write_insns(src_mem.base, 0, &CALL_VDSO_PAYLOAD);
    map_region(
        &plat,
        src_space,
        CODE_VA,
        src_mem.id,
        0,
        PAGE_SIZE,
        Prot::READ.union(Prot::EXEC),
    );
    map_region(
        &plat,
        src_space,
        STACK_VA,
        src_mem.id,
        PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    );
    let ts_va = DATA_VA;
    map_region(
        &plat,
        src_space,
        ts_va,
        src_mem.id,
        2 * PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    );
    let src_ts_host = src_mem.base + 2 * PAGE_SIZE as usize;

    // SAFETY: `src_space` is alive and has no existing mapping at the fixed vDSO hole.
    let mut src_vdso =
        unsafe { install_arm64_vdso(&host, &plat, src_space) }.expect("install src vdso");
    let src_vvar = src_vdso
        .updater_mut()
        .calibrate_from_host(&host)
        .expect("initial bracketed calibration");
    assert!(
        src_vvar.mult != 0 && src_vvar.cntfrq_hz > 0,
        "healthy arm64 host calibration must not trip fallback"
    );

    let mono_before = read_guest_clock(
        &plat,
        src_space,
        src_vcpu,
        src_ts_host,
        ts_va,
        CLOCK_MONOTONIC,
    );
    let real_before = read_guest_clock(
        &plat,
        src_space,
        src_vcpu,
        src_ts_host,
        ts_va,
        CLOCK_REALTIME,
    );
    assert!(mono_before > 0 && real_before > 0);

    // 2. Freeze vvar for snapshot and copy the raw `VvarData` bytes (simulating M11 wire image).
    //    `freeze_for_snapshot_from_host` advances `mono_clamp_ns >= mono_before` while keeping
    //    `(mult, shift, cntfrq_hz)` intact for source-host resume.
    let frozen: VvarData = src_vdso.updater_mut().freeze_for_snapshot_from_host();
    assert!(
        frozen.mono_clamp_ns >= mono_before,
        "frozen mono_clamp_ns ({}) must be >= last guest CLOCK_MONOTONIC ({mono_before})",
        frozen.mono_clamp_ns
    );
    assert_ne!(
        frozen.mult, 0,
        "freeze keeps calibration intact for source-host resume"
    );
    let mut snapshot_vvar_bytes = [0u8; PAGE_SIZE as usize];
    // SAFETY: `src_vdso.vvar_region().base` is a live 4 KiB vvar page.
    unsafe {
        std::ptr::copy_nonoverlapping(
            src_vdso.vvar_region().base as *const u8,
            snapshot_vvar_bytes.as_mut_ptr(),
            PAGE_SIZE as usize,
        );
    }

    src_vdso
        .uninstall(&host, &plat, src_space)
        .expect("uninstall src vdso");
    plat.destroy_vcpu(src_vcpu).expect("destroy src vcpu");
    plat.destroy_address_space(src_space)
        .expect("destroy src space");
    host.release_region(src_mem.id).expect("release src mem");

    // 3. Destination address space: install vDSO, restore frozen vvar bytes via
    //    `VvarUpdater::from_restored_raw`, re-calibrate for destination, and verify monotonicity.
    let dst_space = plat.new_address_space().expect("dst space");
    let dst_vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("dst vcpu");
    let dst_mem = host
        .alloc_backing(3 * PAGE_SIZE as usize)
        .expect("dst code/stack/ts");
    write_insns(dst_mem.base, 0, &CALL_VDSO_PAYLOAD);
    map_region(
        &plat,
        dst_space,
        CODE_VA,
        dst_mem.id,
        0,
        PAGE_SIZE,
        Prot::READ.union(Prot::EXEC),
    );
    map_region(
        &plat,
        dst_space,
        STACK_VA,
        dst_mem.id,
        PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    );
    map_region(
        &plat,
        dst_space,
        ts_va,
        dst_mem.id,
        2 * PAGE_SIZE,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    );
    let dst_ts_host = dst_mem.base + 2 * PAGE_SIZE as usize;

    // SAFETY: `dst_space` is alive with an empty vDSO hole.
    let dst_vdso =
        unsafe { install_arm64_vdso(&host, &plat, dst_space) }.expect("install dst vdso");
    {
        let dst_vvar_ptr = dst_vdso.vvar_region().base as *mut u8;
        // SAFETY: `dst_vvar_ptr` is a live 4 KiB page owned by `dst_vdso`. Neither
        // `dst_vdso.updater()` nor `dst_vdso.updater_mut()` is touched anywhere after
        // `install_arm64_vdso`, and `dst_vdso` remains alive for this entire inner block.
        unsafe {
            std::ptr::copy_nonoverlapping(
                snapshot_vvar_bytes.as_ptr(),
                dst_vvar_ptr,
                PAGE_SIZE as usize,
            );
        }
        // Re-wrap the restored page with `VvarUpdater::from_restored_raw` (which must clear
        // `mult` to 0 while preserving `mono_clamp_ns` so stale source counter ticks can never be
        // interpreted on a destination host) and re-calibrate for the destination host.
        // SAFETY: `dst_vvar_ptr` points to a valid page-aligned `VvarPage` restored from
        // snapshot; `dst_vdso`'s internal updater is never accessed after installation, and
        // `restored_updater` goes out of scope at the end of this block before
        // `dst_vdso.uninstall(...)` releases the backing region.
        let mut restored_updater =
            unsafe { VvarUpdater::from_restored_raw(dst_vvar_ptr as *mut _) }
                .expect("from_restored_raw");
        let pre_cal = restored_updater.snapshot();
        assert_eq!(
            pre_cal.mult, 0,
            "from_restored_raw must disarm vDSO fast path (mult == 0) until destination calibrates"
        );
        assert!(
            pre_cal.mono_clamp_ns >= frozen.mono_clamp_ns,
            "from_restored_raw must preserve mono_clamp_ns across restore"
        );
        let dst_vvar = restored_updater
            .calibrate_from_host(&host)
            .expect("destination bracketed calibration");
        assert!(
            dst_vvar.mult != 0 && dst_vvar.cntfrq_hz > 0,
            "destination calibration must succeed without fallback"
        );

        let mono_after = read_guest_clock(
            &plat,
            dst_space,
            dst_vcpu,
            dst_ts_host,
            ts_va,
            CLOCK_MONOTONIC,
        );
        let real_after = read_guest_clock(
            &plat,
            dst_space,
            dst_vcpu,
            dst_ts_host,
            ts_va,
            CLOCK_REALTIME,
        );
        assert!(
            mono_after >= mono_before,
            "CLOCK_MONOTONIC regressed across restore: before={mono_before}, after={mono_after}"
        );
        assert!(
            mono_after - mono_before < 5_000_000_000,
            "CLOCK_MONOTONIC jumped implausibly (>5s): delta={} ns",
            mono_after - mono_before
        );
        assert!(
            real_after.abs_diff(real_before) < 5_000_000_000,
            "CLOCK_REALTIME jumped implausibly (>5s): before={real_before}, after={real_after}"
        );
    }

    dst_vdso
        .uninstall(&host, &plat, dst_space)
        .expect("uninstall dst vdso");
    plat.destroy_vcpu(dst_vcpu).expect("destroy dst vcpu");
    plat.destroy_address_space(dst_space)
        .expect("destroy dst space");
    host.release_region(dst_mem.id).expect("release dst mem");
}
