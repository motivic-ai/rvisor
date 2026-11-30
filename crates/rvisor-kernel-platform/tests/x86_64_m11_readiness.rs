//! Permanent x86-64 M11 live-migration readiness integration test suite.
//!
//! Exercises:
//! 1. Multi-round KVM pre-copy convergence (`DirtyRing` when supported, `Auto` fallback
//!    otherwise) over a 2 MiB `PDE_PS` huge-page backing with 4 KiB dirty granularity,
//!    followed by destination VM resume (general regs + FP/XSAVE state + 64-bit guest
//!    memory checksum verification).
//! 2. Identical multi-round pre-copy convergence and destination VM resume under
//!    `KvmDirtyMode::LegacyBitmap`.
//! 3. Host CPU info (`x86_64_host_info()` / `host_cpu_features()`) and cross-backend
//!    capability consistency (`SeccompTrapPlatform`, `PtracePlatform`, and optional
//!    `KvmPlatform`).
//! 4. Cross-host `CpuFeatures::guest_view()` + `is_superset_of()` live-migration
//!    acceptance, refusal, cross-vendor normalization, and architectural cascade matrix.
//!
//! All tests are non-ignored and run in default `cargo test`. KVM tests skip cleanly
//! when `/dev/kvm` is unavailable (`PlatformError::Unsupported`).

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use rvisor_kernel_arch::x86_64::{
    CpuFeatures, FpState, PAGE_SIZE, X86_64, X86_64_LAYOUT, XFEATURE_MASK_AVX512,
    XFEATURE_MASK_FPSSE, XFEATURE_MASK_HI16_ZMM, XFEATURE_MASK_OPMASK, XFEATURE_MASK_YMM,
    XFEATURE_MASK_ZMM_HI256, XSAVE_XSTATE_BV_OFFSET, XSTATE_MIN_SIZE, cpuid_guest,
};
use rvisor_kernel_arch::{Arch, ArchKind};
use rvisor_kernel_core::{
    Exit, ExtentRun, GuestRange, Host, HostRegion, MapSource, Platform, PlatformError, Prot,
    SpaceId, VcpuConfig, VcpuId,
};
use rvisor_kernel_platform::{
    KvmDirtyMode, KvmPlatform, LinuxHost, PtracePlatform, SeccompTrapPlatform,
    decode_clflush_line_bytes, host_cpu_features, x86_64_ami_cpu_caps_mask, x86_64_host_info,
};

const PAGE: usize = PAGE_SIZE as usize;
const HUGE_2M: usize = 2 * 1024 * 1024;
const HUGE_2M_PAGES: usize = HUGE_2M / PAGE; // 512

const CODE_VA: u64 = 0x0040_0000;
const STACK_VA: u64 = 0x0041_0000;
const DATA_VA: u64 = 0x0080_0000; // 2 MiB-aligned -> single PDE_PS huge page
const ROUTINE_A_OFFSET: u64 = 0x00;
const ROUTINE_B_OFFSET: u64 = 0x40;

/// Routine A (offset `0x00`): write deterministic per-page tag `r8 ^ (page_idx << 32)`
/// to `rdx` pages starting at `rsi` with page stride `rcx` inside `[rdi ..]`, then `syscall`.
///
/// Inputs:
/// - `rdi`: base VA of 2 MiB data region
/// - `rsi`: starting page index
/// - `rdx`: page count (0 => immediate `syscall`)
/// - `rcx`: page stride
/// - `r8`:  64-bit salt
const ROUTINE_A_CODE: [u8; 36] = [
    0x48, 0x85, 0xd2, // test rdx, rdx
    0x74, 0x1d, // jz done_a (+29 -> offset 34)
    // loop_a (offset 5):
    0x48, 0x89, 0xf0, // mov rax, rsi
    0x48, 0xc1, 0xe0, 0x0c, // shl rax, 12
    0x49, 0x89, 0xf1, // mov r9, rsi
    0x49, 0xc1, 0xe1, 0x20, // shl r9, 32
    0x4d, 0x31, 0xc1, // xor r9, r8
    0x4c, 0x89, 0x0c, 0x07, // mov [rdi + rax], r9
    0x48, 0x01, 0xce, // add rsi, rcx
    0x48, 0xff, 0xca, // dec rdx
    0x75, 0xe3, // jnz loop_a (-29 -> offset 5)
    // done_a (offset 34):
    0x0f, 0x05, // syscall
];

/// Routine B (offset `0x40`): compute 64-bit rolling checksum across the first qword
/// of `rsi` consecutive 4 KiB pages starting at `rdi` into `rax`, then `syscall`.
///
/// Checksum recurrence: `acc = acc.rotate_left(7) ^ *(u64*)(rdi + page * 4096)`.
const ROUTINE_B_CODE: [u8; 28] = [
    0x31, 0xc0, // xor eax, eax
    0x48, 0x85, 0xf6, // test rsi, rsi
    0x74, 0x13, // jz done_b (+19 -> offset 26)
    // loop_b (offset 7):
    0x48, 0xc1, 0xc0, 0x07, // rol rax, 7
    0x48, 0x33, 0x07, // xor rax, [rdi]
    0x48, 0x81, 0xc7, 0x00, 0x10, 0x00, 0x00, // add rdi, 4096
    0x48, 0xff, 0xce, // dec rsi
    0x75, 0xed, // jnz loop_b (-19 -> offset 7)
    // done_b (offset 26):
    0x0f, 0x05, // syscall
];

/// Construct a `KvmPlatform`, returning `None` (clean skip) only when `/dev/kvm`
/// is unavailable on the host (`PlatformError::Unsupported`).
fn try_kvm() -> Option<KvmPlatform> {
    match KvmPlatform::new() {
        Ok(p) => Some(p),
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping KVM test: /dev/kvm not available on this host");
            None
        }
        Err(e) => panic!("unexpected KvmPlatform::new() error: {e:?}"),
    }
}

/// RAII guard that releases a `HostRegion` on drop.
struct BackingGuard<'a> {
    host: &'a LinuxHost,
    region: HostRegion,
}

impl<'a> BackingGuard<'a> {
    fn alloc(host: &'a LinuxHost, size: usize) -> Self {
        let region = host.alloc_backing(size).expect("alloc_backing");
        Self { host, region }
    }
}

impl Drop for BackingGuard<'_> {
    fn drop(&mut self) {
        let _ = self.host.release_region(self.region.id);
    }
}

/// RAII guard that destroys a KVM vCPU and address space on drop.
struct KvmVmGuard<'a> {
    kvm: &'a KvmPlatform,
    space: SpaceId,
    vcpu: VcpuId,
}

impl<'a> KvmVmGuard<'a> {
    fn new(kvm: &'a KvmPlatform) -> Self {
        let space = kvm.new_address_space().expect("new_address_space");
        let vcpu = kvm
            .new_vcpu(&VcpuConfig {
                id: VcpuId(0),
                ..Default::default()
            })
            .expect("new_vcpu");
        Self { kvm, space, vcpu }
    }
}

impl Drop for KvmVmGuard<'_> {
    fn drop(&mut self) {
        let _ = self.kvm.set_dirty_tracking(false);
        let _ = self.kvm.destroy_vcpu(self.vcpu);
        let _ = self.kvm.destroy_address_space(self.space);
    }
}

fn write_bytes(base: usize, offset: usize, bytes: &[u8]) {
    // SAFETY: Caller passes an active host backing mapping covering `[offset..offset + bytes.len())`.
    unsafe {
        core::ptr::copy_nonoverlapping(bytes.as_ptr(), (base + offset) as *mut u8, bytes.len());
    }
}

fn copy_backing_range(src_base: usize, dst_base: usize, byte_offset: usize, byte_len: usize) {
    // SAFETY: Caller passes two distinct active host backing mappings covering
    // `[byte_offset..byte_offset + byte_len)`.
    unsafe {
        core::ptr::copy_nonoverlapping(
            (src_base + byte_offset) as *const u8,
            (dst_base + byte_offset) as *mut u8,
            byte_len,
        );
    }
}

fn backing_slice(base: usize, len: usize) -> &'static [u8] {
    // SAFETY: Caller guarantees the backing mapping remains live for the duration of the slice use.
    unsafe { core::slice::from_raw_parts(base as *const u8, len) }
}

fn fp_state_to_image(kvm: &KvmPlatform, fp: &FpState) -> Vec<u8> {
    let size = kvm.caps().fp_state.size as usize;
    let mut buf = vec![0u8; size];
    buf[..FpState::FXSAVE_SIZE].copy_from_slice(&fp.to_le_bytes());
    if size >= XSTATE_MIN_SIZE {
        buf[XSAVE_XSTATE_BV_OFFSET..XSAVE_XSTATE_BV_OFFSET + 8]
            .copy_from_slice(&XFEATURE_MASK_FPSSE.to_le_bytes());
    }
    buf
}

fn fp_state_from_image(buf: &[u8]) -> FpState {
    let fixed: &[u8; FpState::FXSAVE_SIZE] = buf[..FpState::FXSAVE_SIZE].try_into().unwrap();
    FpState::from_le_bytes(fixed)
}

fn expected_page_tag(salt: u64, page_idx: u64) -> u64 {
    salt ^ (page_idx << 32)
}

fn expected_checksum(page_tags: &[u64]) -> u64 {
    let mut acc = 0u64;
    for &tag in page_tags {
        acc = acc.rotate_left(7) ^ tag;
    }
    acc
}

fn run_precopy_convergence_and_resume(requested_mode: KvmDirtyMode) {
    let src_host = LinuxHost::new();
    let src_code = BackingGuard::alloc(&src_host, PAGE);
    let src_data = BackingGuard::alloc(&src_host, HUGE_2M);
    write_bytes(
        src_code.region.base,
        ROUTINE_A_OFFSET as usize,
        &ROUTINE_A_CODE,
    );
    write_bytes(
        src_code.region.base,
        ROUTINE_B_OFFSET as usize,
        &ROUTINE_B_CODE,
    );

    let src_kvm = KvmPlatform::with_registry_and_dirty_mode(src_host.registry(), requested_mode)
        .expect("create source KvmPlatform");
    match requested_mode {
        KvmDirtyMode::DirtyRing => assert_eq!(src_kvm.dirty_mode(), KvmDirtyMode::DirtyRing),
        KvmDirtyMode::LegacyBitmap => {
            assert_eq!(src_kvm.dirty_mode(), KvmDirtyMode::LegacyBitmap)
        }
        KvmDirtyMode::Auto => {}
    }

    let src_vm = KvmVmGuard::new(&src_kvm);
    src_kvm
        .map(
            src_vm.space,
            GuestRange::new(CODE_VA, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: src_code.region.id,
                offset: 0,
                len: PAGE_SIZE,
            }),
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map source code");
    src_kvm
        .map(
            src_vm.space,
            GuestRange::new(DATA_VA, HUGE_2M as u64),
            MapSource::Extents(ExtentRun {
                region: src_data.region.id,
                offset: 0,
                len: HUGE_2M as u64,
            }),
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map source 2 MiB data");

    let stats = src_kvm
        .page_table_stats(src_vm.space)
        .expect("page_table_stats");
    assert_eq!(
        stats.huge_pdes, 1,
        "2 MiB-aligned data region must use a 2 MiB PDE_PS huge page"
    );

    // Seed distinctive FP/XMM state on the source vCPU so we verify FP migration too.
    let mut fp_seed = FpState::default_user();
    fp_seed.xmm_space[0] = [0x1122_3344_5566_7788, 0x99aa_bbcc_ddee_ff00];
    fp_seed.xmm_space[5] = [0xcafe_babe_dead_beef, 0x0123_4567_89ab_cdef];
    src_kvm
        .set_fp_state(src_vm.vcpu, &fp_state_to_image(&src_kvm, &fp_seed))
        .expect("seed source fp_state");

    // Warm up the code page NPT/EPT entry before enabling dirty tracking.
    let mut regs = X86_64::init_user_regs(CODE_VA + ROUTINE_A_OFFSET, STACK_VA);
    X86_64::set_tls(&mut regs, DATA_VA + 0x100);
    regs.rdi = DATA_VA;
    regs.rsi = 0;
    regs.rdx = 0;
    regs.rcx = 1;
    regs.r8 = 0;
    assert_eq!(
        src_kvm.run(src_vm.vcpu, src_vm.space, &mut regs).unwrap(),
        Exit::Syscall
    );

    // Destination host + fresh 2 MiB backing (zero-initialized).
    let dst_host = LinuxHost::new();
    let dst_code = BackingGuard::alloc(&dst_host, PAGE);
    let dst_data = BackingGuard::alloc(&dst_host, HUGE_2M);
    write_bytes(
        dst_code.region.base,
        ROUTINE_A_OFFSET as usize,
        &ROUTINE_A_CODE,
    );
    write_bytes(
        dst_code.region.base,
        ROUTINE_B_OFFSET as usize,
        &ROUTINE_B_CODE,
    );

    let mut expected_tags = vec![0u64; HUGE_2M_PAGES];

    src_kvm
        .set_dirty_tracking(true)
        .expect("set_dirty_tracking(true)");
    let initial_clean = src_kvm.take_dirty().expect("initial clean take_dirty");
    assert!(
        initial_clean.ranges.is_empty(),
        "expected empty dirty set immediately after enabling dirty tracking, got {:?}",
        initial_clean.ranges
    );

    let drain_and_copy = |expected_pages: &[u64], round_label: &str| {
        let dirty = src_kvm
            .take_dirty()
            .unwrap_or_else(|| panic!("{round_label}: take_dirty returned None"));
        let mut got_pages = Vec::new();
        for range in &dirty.ranges {
            assert_eq!(
                range.region, src_data.region.id,
                "{round_label}: unexpected dirty region {:?}",
                range.region
            );
            copy_backing_range(
                src_data.region.base,
                dst_data.region.base,
                (range.page_offset as usize) * PAGE,
                (range.page_count as usize) * PAGE,
            );
            for p in range.page_offset..range.page_offset + range.page_count {
                got_pages.push(p);
            }
        }
        got_pages.sort_unstable();
        assert_eq!(
            got_pages,
            expected_pages,
            "{round_label} ({:?}): dirty page set mismatch",
            src_kvm.dirty_mode()
        );
    };

    // Round 0 (bulk): guest writes all 512 pages with salt = 0x1000.
    regs.rip = CODE_VA + ROUTINE_A_OFFSET;
    regs.rdi = DATA_VA;
    regs.rsi = 0;
    regs.rdx = HUGE_2M_PAGES as u64;
    regs.rcx = 1;
    regs.r8 = 0x1000;
    assert_eq!(
        src_kvm.run(src_vm.vcpu, src_vm.space, &mut regs).unwrap(),
        Exit::Syscall
    );
    for (p, slot) in expected_tags.iter_mut().enumerate() {
        *slot = expected_page_tag(0x1000, p as u64);
    }
    let round0_expected: Vec<u64> = (0..HUGE_2M_PAGES as u64).collect();
    drain_and_copy(&round0_expected, "round 0 (bulk 512 pages)");

    // Round 1 (pre-copy iteration): guest mutates 64 sparse pages (every 8th page, salt = 0x2000).
    regs.rip = CODE_VA + ROUTINE_A_OFFSET;
    regs.rdi = DATA_VA;
    regs.rsi = 0;
    regs.rdx = 64;
    regs.rcx = 8;
    regs.r8 = 0x2000;
    assert_eq!(
        src_kvm.run(src_vm.vcpu, src_vm.space, &mut regs).unwrap(),
        Exit::Syscall
    );
    let round1_expected: Vec<u64> = (0..64u64).map(|i| i * 8).collect();
    for &p in &round1_expected {
        expected_tags[p as usize] = expected_page_tag(0x2000, p);
    }
    drain_and_copy(&round1_expected, "round 1 (pre-copy 64 sparse pages)");

    // Round 2 (stop-and-copy): guest mutates 4 specific pages ([0, 127, 256, 511], salt = 0x3000).
    let round2_pages: [u64; 4] = [0, 127, 256, 511];
    for &p in &round2_pages {
        regs.rip = CODE_VA + ROUTINE_A_OFFSET;
        regs.rdi = DATA_VA;
        regs.rsi = p;
        regs.rdx = 1;
        regs.rcx = 1;
        regs.r8 = 0x3000;
        assert_eq!(
            src_kvm.run(src_vm.vcpu, src_vm.space, &mut regs).unwrap(),
            Exit::Syscall
        );
        expected_tags[p as usize] = expected_page_tag(0x3000, p);
    }
    drain_and_copy(&round2_pages, "round 2 (stop-and-copy 4 pages)");

    // Round 3 (quiescent verify): 0 dirty pages.
    drain_and_copy(&[], "round 3 (quiescent)");

    src_kvm
        .set_dirty_tracking(false)
        .expect("set_dirty_tracking(false)");

    // Verify exact byte-for-byte equality across the entire 2 MiB backing.
    assert_eq!(
        backing_slice(dst_data.region.base, HUGE_2M),
        backing_slice(src_data.region.base, HUGE_2M),
        "destination 2 MiB backing must match source byte-for-byte after convergence"
    );

    // Capture source vCPU FP/XSAVE state + Regs, then resume on a brand-new destination VM.
    let mut migrated_fp = vec![0u8; src_kvm.caps().fp_state.size as usize];
    src_kvm
        .get_fp_state(src_vm.vcpu, &mut migrated_fp)
        .expect("capture source fp_state");
    let mut dst_regs = regs;

    let dst_kvm =
        KvmPlatform::with_registry(dst_host.registry()).expect("create destination KvmPlatform");
    let dst_vm = KvmVmGuard::new(&dst_kvm);
    dst_kvm
        .map(
            dst_vm.space,
            GuestRange::new(CODE_VA, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: dst_code.region.id,
                offset: 0,
                len: PAGE_SIZE,
            }),
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map destination code");
    dst_kvm
        .map(
            dst_vm.space,
            GuestRange::new(DATA_VA, HUGE_2M as u64),
            MapSource::Extents(ExtentRun {
                region: dst_data.region.id,
                offset: 0,
                len: HUGE_2M as u64,
            }),
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map destination 2 MiB data");

    dst_kvm
        .set_fp_state(dst_vm.vcpu, &migrated_fp)
        .expect("restore destination fp_state");

    dst_regs.rip = CODE_VA + ROUTINE_B_OFFSET;
    dst_regs.rdi = DATA_VA;
    dst_regs.rsi = HUGE_2M_PAGES as u64;
    assert_eq!(
        dst_kvm
            .run(dst_vm.vcpu, dst_vm.space, &mut dst_regs)
            .expect("run checksum routine on destination VM"),
        Exit::Syscall
    );

    let want_checksum = expected_checksum(&expected_tags);
    assert_eq!(
        dst_regs.rax, want_checksum,
        "destination VM guest-computed 64-bit checksum mismatch"
    );
    assert_eq!(
        X86_64::tls(&dst_regs),
        DATA_VA + 0x100,
        "TLS fs_base must be preserved across destination VM resume"
    );

    let mut dst_fp_out = vec![0u8; dst_kvm.caps().fp_state.size as usize];
    dst_kvm
        .get_fp_state(dst_vm.vcpu, &mut dst_fp_out)
        .expect("read back destination fp_state");
    let fp_after = fp_state_from_image(&dst_fp_out);
    assert_eq!(fp_after.xmm_space[0], fp_seed.xmm_space[0]);
    assert_eq!(fp_after.xmm_space[5], fp_seed.xmm_space[5]);
    assert_eq!(fp_after.fcw, FpState::DEFAULT_FCW);
    assert_eq!(fp_after.mxcsr, FpState::DEFAULT_MXCSR);
}

#[test]
fn kvm_x86_64_m11_precopy_convergence_dirty_ring_and_destination_resume() {
    let Some(probe) = try_kvm() else {
        return;
    };
    let mode = if probe.dirty_mode() == KvmDirtyMode::DirtyRing {
        KvmDirtyMode::DirtyRing
    } else {
        eprintln!("host KVM kernel lacks DirtyRing; running with Auto mode");
        KvmDirtyMode::Auto
    };
    drop(probe);

    run_precopy_convergence_and_resume(mode);
}

#[test]
fn kvm_x86_64_m11_precopy_convergence_legacy_bitmap_and_destination_resume() {
    if try_kvm().is_none() {
        return;
    }

    run_precopy_convergence_and_resume(KvmDirtyMode::LegacyBitmap);
}

#[test]
fn x86_64_host_info_and_backend_caps_consistency() {
    let raw = host_cpu_features();
    let info = x86_64_host_info();

    assert_eq!(info.features, raw);
    assert_eq!(info.guest_view, info.features.guest_view());
    assert_eq!(
        info.guest_view,
        info.guest_view.guest_view(),
        "guest_view() must be idempotent"
    );
    assert!(
        info.features.is_superset_of(&info.guest_view),
        "raw host features must be a superset of guest_view"
    );
    assert_eq!(
        info.ami_cpu_caps_mask,
        x86_64_ami_cpu_caps_mask(&info.features)
    );
    assert_eq!(info.page_size_bytes, 4096);
    assert!(
        info.clflush_line_bytes >= 32 && info.clflush_line_bytes.is_power_of_two(),
        "clflush_line_bytes ({}) must be a power of two >= 32",
        info.clflush_line_bytes
    );
    assert_eq!(
        info.clflush_line_bytes,
        decode_clflush_line_bytes(info.features.clflush_size)
    );
    assert_eq!(info.phys_addr_bits, info.features.phys_addr_bits);
    assert_eq!(info.virt_addr_bits, info.features.virt_addr_bits);
    assert_eq!(info.xcr0_mask, info.features.xcr0);

    // Verify boolean flags and AMI cap bits agree with raw CpuFeatures bits.
    assert_eq!(
        info.has_rdtscp,
        (info.features.ext_leaf1_edx & (1 << 27)) != 0
    );
    assert_eq!(info.has_fsgsbase, (info.features.leaf7_ebx & (1 << 0)) != 0);
    assert_eq!(
        (info.ami_cpu_caps_mask & (1 << 0)) != 0,
        (info.features.leaf1_ecx & (1 << 20)) != 0,
        "X86_SSE4_2"
    );
    assert_eq!(
        (info.ami_cpu_caps_mask & (1 << 1)) != 0,
        (info.features.leaf1_ecx & (1 << 25)) != 0,
        "X86_AES_NI"
    );
    assert_eq!(
        (info.ami_cpu_caps_mask & (1 << 2)) != 0,
        (info.features.leaf1_ecx & (1 << 1)) != 0,
        "X86_PCLMULQDQ"
    );
    assert_eq!(
        (info.ami_cpu_caps_mask & (1 << 3)) != 0,
        (info.features.leaf7_ebx & (1 << 5)) != 0,
        "X86_AVX2"
    );
    assert_eq!(
        (info.ami_cpu_caps_mask & (1 << 4)) != 0,
        (info.features.leaf7_ebx & (1 << 16)) != 0,
        "X86_AVX512F"
    );
    assert_eq!(
        (info.ami_cpu_caps_mask & (1 << 5)) != 0,
        (info.features.leaf7_ecx & (1 << 11)) != 0,
        "X86_AVX512_VNNI"
    );
    assert_eq!(
        (info.ami_cpu_caps_mask & (1 << 6)) != 0,
        (info.features.leaf7_1_eax & (1 << 5)) != 0,
        "X86_AVX512_BF16"
    );
    assert_eq!(
        (info.ami_cpu_caps_mask & (1 << 7)) != 0,
        (info.features.leaf7_edx & (1 << 24)) != 0,
        "X86_AMX_TILE"
    );

    // Cross-backend PlatformCaps consistency.
    let systrap = SeccompTrapPlatform::new().expect("SeccompTrapPlatform::new");
    let ptrace = PtracePlatform::new().expect("PtracePlatform::new");
    let systrap_caps = systrap.caps();
    let ptrace_caps = ptrace.caps();

    assert_eq!(systrap_caps.arch, ArchKind::X86_64);
    assert_eq!(ptrace_caps.arch, ArchKind::X86_64);
    assert_eq!(systrap.layout(), X86_64_LAYOUT);
    assert_eq!(ptrace.layout(), X86_64_LAYOUT);
    assert!(
        systrap_caps.fp_state.size as usize >= FpState::FXSAVE_SIZE,
        "fp_state.size ({}) must be >= 512",
        systrap_caps.fp_state.size
    );
    assert_eq!(
        systrap_caps.fp_state, ptrace_caps.fp_state,
        "SeccompTrapPlatform and PtracePlatform must report identical fp_state layout"
    );

    if let Some(kvm) = try_kvm() {
        let kvm_caps = kvm.caps();
        assert_eq!(kvm_caps.arch, ArchKind::X86_64);
        assert_eq!(kvm.layout(), X86_64_LAYOUT);
        assert!(kvm_caps.fp_state.size as usize >= FpState::FXSAVE_SIZE);
        assert_eq!(
            kvm_caps.fp_state.feature_mask & !systrap_caps.fp_state.feature_mask,
            0,
            "KVM fp_state.feature_mask must be a subset of host XSAVE feature_mask"
        );
        if kvm_caps.fp_state.feature_mask == systrap_caps.fp_state.feature_mask {
            assert_eq!(
                kvm_caps.fp_state, systrap_caps.fp_state,
                "KVM fp_state layout must match SeccompTrapPlatform when XCR0 masks match"
            );
        }

        let kvm_features = kvm.host_cpu_features();
        let kvm_view = kvm_features.guest_view();
        assert_eq!(kvm_view, kvm_view.guest_view());
        assert!(kvm_features.is_superset_of(&kvm_view));
        // KVM strips FSGSBASE (and any host-only bits KVM does not advertise), so the host's
        // guest_view must always be a superset of KVM's guest_view.
        assert!(
            info.guest_view.is_superset_of(&kvm_view),
            "host guest_view must be a superset of KvmPlatform::host_cpu_features().guest_view()"
        );
    }
}

#[test]
fn x86_64_cross_host_cpu_feature_compatibility_and_refusal_matrix() {
    const LEAF1_ECX_PCLMULQDQ: u32 = 1 << 1;
    const LEAF1_ECX_FMA: u32 = 1 << 12;
    const LEAF1_ECX_SSE4_2: u32 = 1 << 20;
    const LEAF1_ECX_AES: u32 = 1 << 25;
    const LEAF1_ECX_XSAVE: u32 = 1 << 26;
    const LEAF1_ECX_OSXSAVE: u32 = cpuid_guest::LEAF1_ECX_OSXSAVE;
    const LEAF1_ECX_AVX: u32 = cpuid_guest::LEAF1_ECX_AVX;
    const LEAF1_ECX_F16C: u32 = 1 << 29;
    const LEAF1_EDX_BASE: u32 = (1 << 0) | (1 << 4) | (1 << 24) | (1 << 25) | (1 << 26); // FPU,TSC,FXSR,SSE,SSE2
    const LEAF7_EBX_AVX2: u32 = 1 << 5;
    const LEAF7_EBX_BMI2: u32 = 1 << 8;
    const LEAF7_EBX_AVX512F: u32 = 1 << 16;
    const LEAF7_EBX_AVX512DQ: u32 = 1 << 17;
    const LEAF7_EBX_AVX512VL: u32 = 1 << 31;
    const LEAF7_ECX_AVX512_VNNI: u32 = 1 << 11;
    const LEAF7_1_EAX_AVX512_BF16: u32 = 1 << 5;
    const EXT1_EDX_BASE: u32 = (1 << 11) | (1 << 20) | (1 << 29); // SYSCALL, NX, LM

    let baseline = CpuFeatures {
        vendor_id: *b"GenuineIntel",
        leaf1_ecx: LEAF1_ECX_SSE4_2
            | LEAF1_ECX_PCLMULQDQ
            | LEAF1_ECX_AES
            | LEAF1_ECX_XSAVE
            | LEAF1_ECX_OSXSAVE,
        leaf1_edx: LEAF1_EDX_BASE,
        ext_leaf1_edx: EXT1_EDX_BASE,
        phys_addr_bits: 46,
        virt_addr_bits: 48,
        clflush_size: 8,
        xcr0: XFEATURE_MASK_FPSSE,
        ..CpuFeatures::default()
    };

    let avx2_host = CpuFeatures {
        leaf1_ecx: baseline.leaf1_ecx | LEAF1_ECX_AVX | LEAF1_ECX_FMA | LEAF1_ECX_F16C,
        leaf7_ebx: LEAF7_EBX_AVX2 | LEAF7_EBX_BMI2,
        xcr0: XFEATURE_MASK_FPSSE | XFEATURE_MASK_YMM,
        ..baseline
    };

    let avx512_host = CpuFeatures {
        leaf7_ebx: avx2_host.leaf7_ebx
            | LEAF7_EBX_AVX512F
            | LEAF7_EBX_AVX512DQ
            | LEAF7_EBX_AVX512VL,
        leaf7_ecx: LEAF7_ECX_AVX512_VNNI,
        leaf7_1_eax: LEAF7_1_EAX_AVX512_BF16,
        xcr0: XFEATURE_MASK_FPSSE | XFEATURE_MASK_YMM | XFEATURE_MASK_AVX512,
        ..avx2_host
    };

    // 1. Cross-vendor normalization: identical features on GenuineIntel vs AuthenticAMD
    //    produce identical guest_view() and are mutually compatible.
    let intel = avx512_host;
    let amd = CpuFeatures {
        vendor_id: *b"AuthenticAMD",
        ..avx512_host
    };
    assert_eq!(intel.guest_view(), amd.guest_view());
    assert_eq!(intel.guest_view().vendor_id, [0; 12]);
    assert!(intel.guest_view().is_superset_of(&amd.guest_view()));
    assert!(amd.guest_view().is_superset_of(&intel.guest_view()));

    // 2. Superset upgrades accepted: baseline -> AVX2 -> AVX-512.
    let base_v = baseline.guest_view();
    let avx2_v = avx2_host.guest_view();
    let avx512_v = avx512_host.guest_view();

    assert!(avx2_v.is_superset_of(&base_v));
    assert!(avx512_v.is_superset_of(&base_v));
    assert!(avx512_v.is_superset_of(&avx2_v));
    // Downgrades refused.
    assert!(!base_v.is_superset_of(&avx2_v));
    assert!(!base_v.is_superset_of(&avx512_v));
    assert!(!avx2_v.is_superset_of(&avx512_v));

    // 3. Single missing required feature refused.
    type FeatureMutator = fn(&mut CpuFeatures);
    let refusal_cases: [(&str, FeatureMutator); 12] = [
        ("missing AVX-512F", |f| f.leaf7_ebx &= !LEAF7_EBX_AVX512F),
        ("missing AVX2", |f| f.leaf7_ebx &= !LEAF7_EBX_AVX2),
        ("missing AVX", |f| f.leaf1_ecx &= !LEAF1_ECX_AVX),
        ("missing BMI2", |f| f.leaf7_ebx &= !LEAF7_EBX_BMI2),
        ("missing AES-NI", |f| f.leaf1_ecx &= !LEAF1_ECX_AES),
        ("missing PCLMULQDQ", |f| f.leaf1_ecx &= !LEAF1_ECX_PCLMULQDQ),
        ("missing SSE4.2", |f| f.leaf1_ecx &= !LEAF1_ECX_SSE4_2),
        ("missing XCR0 YMM", |f| f.xcr0 &= !XFEATURE_MASK_YMM),
        ("missing XCR0 AVX-512", |f| f.xcr0 &= !XFEATURE_MASK_AVX512),
        ("smaller virt_addr_bits", |f| f.virt_addr_bits -= 1),
        ("smaller phys_addr_bits", |f| f.phys_addr_bits -= 1),
        ("mismatched clflush_size", |f| f.clflush_size = 16),
    ];

    for (label, mutate) in refusal_cases {
        let mut dest = avx512_host;
        mutate(&mut dest);
        assert!(
            !dest.guest_view().is_superset_of(&avx512_v),
            "refusal matrix case '{label}' must be rejected by is_superset_of"
        );
    }

    // 4. Architectural guest_view() cascades.
    // Clearing OSXSAVE clears XCR0 and all AVX / AVX-512 dependent bits.
    let mut no_osxsave = avx512_host;
    no_osxsave.leaf1_ecx &= !LEAF1_ECX_OSXSAVE;
    let no_osxsave_v = no_osxsave.guest_view();
    assert_eq!(no_osxsave_v.xcr0, 0);
    assert_eq!(
        no_osxsave_v.leaf1_ecx & (LEAF1_ECX_AVX | LEAF1_ECX_FMA | LEAF1_ECX_F16C),
        0
    );
    assert_eq!(
        no_osxsave_v.leaf7_ebx
            & (LEAF7_EBX_AVX2 | LEAF7_EBX_AVX512F | LEAF7_EBX_AVX512DQ | LEAF7_EBX_AVX512VL),
        0
    );
    assert_eq!(no_osxsave_v.leaf7_ecx & LEAF7_ECX_AVX512_VNNI, 0);
    assert_eq!(no_osxsave_v.leaf7_1_eax & LEAF7_1_EAX_AVX512_BF16, 0);
    // Non-vector features (e.g. SSE4.2, AES, PCLMULQDQ, BMI2) remain intact.
    assert_ne!(no_osxsave_v.leaf1_ecx & LEAF1_ECX_SSE4_2, 0);
    assert_ne!(no_osxsave_v.leaf7_ebx & LEAF7_EBX_BMI2, 0);

    // Clearing AVX clears YMM + AVX-512 XCR0 components and all AVX/AVX-512 dependent bits
    // while keeping x87/SSE XCR0 bits intact.
    let mut no_avx = avx512_host;
    no_avx.leaf1_ecx &= !LEAF1_ECX_AVX;
    let no_avx_v = no_avx.guest_view();
    assert_eq!(no_avx_v.xcr0, XFEATURE_MASK_FPSSE);
    assert_eq!(
        no_avx_v.leaf1_ecx & (LEAF1_ECX_AVX | LEAF1_ECX_FMA | LEAF1_ECX_F16C),
        0
    );
    assert_eq!(
        no_avx_v.leaf7_ebx
            & (LEAF7_EBX_AVX2 | LEAF7_EBX_AVX512F | LEAF7_EBX_AVX512DQ | LEAF7_EBX_AVX512VL),
        0
    );
    assert_eq!(no_avx_v.leaf7_ecx & LEAF7_ECX_AVX512_VNNI, 0);
    assert_eq!(no_avx_v.leaf7_1_eax & LEAF7_1_EAX_AVX512_BF16, 0);

    // Partial AVX-512 XCR0 (e.g. missing HI16_ZMM) clears all AVX-512 bits while preserving AVX/YMM.
    let mut partial_avx512 = avx512_host;
    partial_avx512.xcr0 &= !XFEATURE_MASK_HI16_ZMM;
    let partial_v = partial_avx512.guest_view();
    assert_eq!(partial_v.xcr0, XFEATURE_MASK_FPSSE | XFEATURE_MASK_YMM);
    assert_eq!(
        partial_v.xcr0 & (XFEATURE_MASK_OPMASK | XFEATURE_MASK_ZMM_HI256 | XFEATURE_MASK_HI16_ZMM),
        0
    );
    assert_ne!(partial_v.leaf1_ecx & LEAF1_ECX_AVX, 0);
    assert_ne!(partial_v.leaf7_ebx & LEAF7_EBX_AVX2, 0);
    assert_eq!(partial_v.leaf7_ebx & LEAF7_EBX_AVX512F, 0);
    assert_eq!(partial_v.leaf7_ecx & LEAF7_ECX_AVX512_VNNI, 0);
    assert_eq!(partial_v.leaf7_1_eax & LEAF7_1_EAX_AVX512_BF16, 0);
}
