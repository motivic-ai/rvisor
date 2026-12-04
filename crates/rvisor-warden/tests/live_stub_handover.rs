#![forbid(unsafe_code)]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

//! End-to-end integration tests for `rvisor_warden::live_stub_handover` (Issue #953).
//!
//! Tests:
//! 1. Commit & continue: real `SeccompTrapPlatform` space + vCPU + `LinuxHost`
//!    backing regions handed over via `handover_live_stub_blue` <->
//!    `handover_live_stub_green` over `UnixSocketHandoverTransport`, dropping
//!    Blue's platform completely and verifying continuous guest execution on Green.
//! 2. Pre-commit crash-injection rollback: `BlueAfterReadyBeforeCommit` and
//!    `GreenAfterReadyBeforeCommit` abort Green cleanly (zero leaked regions) and
//!    thaw Blue via `abort_space_handoff` so Blue resumes executing cleanly.
//! 3. Post-commit crash safety (`BlueAfterCommitBeforeExit`) and malformed /
//!    truncated / duplicate-FD / ABI-digest-mismatch envelope rejection.

use std::fs::File;
use std::os::fd::OwnedFd;
use std::os::unix::fs::FileExt;
use std::sync::Arc;
use std::thread;

use rvisor_kernel_arch::Arch;
#[cfg(target_arch = "aarch64")]
use rvisor_kernel_arch::arm64::Arm64 as TargetArch;
#[cfg(target_arch = "x86_64")]
use rvisor_kernel_arch::x86_64::X86_64 as TargetArch;
use rvisor_kernel_core::{
    Exit, ExtentRun, GuestRange, Host, MapSource, Platform, Prot, RegionId, SpaceId, VcpuConfig,
    VcpuId,
};
type TargetRegs = <TargetArch as Arch>::Regs;
use rvisor_kernel_platform::{
    BackingRegistry, LIVE_STUB_FD_COUNT, LinuxHost, LiveStubExportV1, SeccompTrapConfig,
    SeccompTrapPlatform,
};
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_warden::handover_transport::{UnixSocketHandoverTransport, create_payload_fd};
use rvisor_warden::live_stub_handover::{
    BlueLiveStubHandoverConfig, BlueLiveStubHandoverState, EXTENT_LABEL_LIVE_STUB_EXPORT,
    EXTERNAL_FD_LABEL_LIVE_STUB_FD, GreenLiveStubHandoverConfig, LiveStubHandoverInlineMeta,
    handover_live_stub_blue, handover_live_stub_green,
};
use rvisor_warden_snapshot::{
    CrashInjector, CrashPoint, ExtentPayloadDescriptor, ExternalFdDescriptor, ExternalFdKind,
    HandoverEnvelope, HandoverMessage, HandoverMetadata, HandoverTransport, PlacementEpochFence,
    TableImageDescriptor,
};

const PAGE: u64 = 4096;
const CODE_VA: u64 = 0x0040_0000;
const DATA_VA: u64 = 0x0050_0000;
const RW: Prot = Prot::READ.union(Prot::WRITE);
const RX: Prot = Prot::READ.union(Prot::EXEC);

const CANARY_A: u64 = 0xDEAD_BEEF_CAFE_0001;
const CANARY_B: u64 = 0x1122_3344_5566_7788;
const LIFELINE_NS: u64 = 100_000_000; // 100 ms

/// Verified x86-64 guest payload:
/// - Trap 1: writes CANARY_A (`rsi`) to `[DATA_VA]` (`rdi`), loads `xmm0 = rsi`,
///   increments `r12`, `mov eax, 39; syscall`.
/// - Trap 2: reads `[DATA_VA]` into `r13`, writes CANARY_B (`r14`) to `[DATA_VA + 8]`,
///   reads `xmm0` into `r15`, increments `r12`, `mov eax, 39; syscall`.
/// - Trap 3: increments `r12`, `mov eax, 39; syscall`.
#[cfg(target_arch = "x86_64")]
fn guest_payload_bytes() -> Vec<u8> {
    vec![
        // Trap 1
        0x48, 0x89, 0x37, // mov [rdi], rsi
        0x66, 0x48, 0x0f, 0x6e, 0xc6, // movq xmm0, rsi
        0x49, 0xff, 0xc4, // inc r12
        0xb8, 0x27, 0x00, 0x00, 0x00, // mov eax, 39
        0x0f, 0x05, // syscall
        // Trap 2
        0x4c, 0x8b, 0x2f, // mov r13, [rdi]
        0x4c, 0x89, 0x77, 0x08, // mov [rdi + 8], r14
        0x66, 0x49, 0x0f, 0x7e, 0xc7, // movq r15, xmm0
        0x49, 0xff, 0xc4, // inc r12
        0xb8, 0x27, 0x00, 0x00, 0x00, // mov eax, 39
        0x0f, 0x05, // syscall
        // Trap 3
        0x49, 0xff, 0xc4, // inc r12
        0xb8, 0x27, 0x00, 0x00, 0x00, // mov eax, 39
        0x0f, 0x05, // syscall
    ]
}

/// Verified AArch64 guest payload:
/// - Trap 1: writes `x1` (CANARY_A) to `[x0]`, `x2 += 1`, `mov x8, #172; svc #0`.
/// - Trap 2: loads `[x0]` into `x3`, writes `x4` (CANARY_B) to `[x0 + 8]`,
///   `x2 += 1`, `mov x8, #172; svc #0`.
/// - Trap 3: `x2 += 1`, `mov x8, #172; svc #0`.
#[cfg(target_arch = "aarch64")]
fn guest_payload_bytes() -> Vec<u8> {
    let insns: [u32; 12] = [
        0xF900_0001, // str x1, [x0]
        0x9100_0442, // add x2, x2, #1
        0xD280_1588, // mov x8, #172
        0xD400_0001, // svc #0
        0xF940_0003, // ldr x3, [x0]
        0xF900_0404, // str x4, [x0, #8]
        0x9100_0442, // add x2, x2, #1
        0xD280_1588, // mov x8, #172
        0xD400_0001, // svc #0
        0x9100_0442, // add x2, x2, #1
        0xD280_1588, // mov x8, #172
        0xD400_0001, // svc #0
    ];
    let mut out = Vec::with_capacity(insns.len() * 4);
    for insn in insns {
        out.extend_from_slice(&insn.to_le_bytes());
    }
    out
}

fn init_guest_regs() -> TargetRegs {
    let mut regs = TargetArch::init_user_regs(CODE_VA, DATA_VA + PAGE);
    #[cfg(target_arch = "x86_64")]
    {
        regs.rdi = DATA_VA;
        regs.rsi = CANARY_A;
        regs.r12 = 0;
        regs.r14 = CANARY_B;
    }
    #[cfg(target_arch = "aarch64")]
    {
        regs.pt.x[0] = DATA_VA;
        regs.pt.x[1] = CANARY_A;
        regs.pt.x[2] = 0;
        regs.pt.x[4] = CANARY_B;
    }
    regs
}

fn guest_counter(regs: &TargetRegs) -> u64 {
    #[cfg(target_arch = "x86_64")]
    {
        regs.r12
    }
    #[cfg(target_arch = "aarch64")]
    {
        regs.pt.x[2]
    }
}

fn assert_trap2_regs(regs: &TargetRegs) {
    assert_eq!(
        guest_counter(regs),
        2,
        "syscall sequence must be continuous"
    );
    #[cfg(target_arch = "x86_64")]
    {
        assert_eq!(regs.r13, CANARY_A, "guest must read CANARY_A intact");
        assert_eq!(
            regs.r15, CANARY_A,
            "guest must observe preserved XMM0 state across handover"
        );
    }
    #[cfg(target_arch = "aarch64")]
    {
        assert_eq!(regs.pt.x[3], CANARY_A, "guest must read CANARY_A intact");
    }
}

/// Safely write `bytes` at `offset` into an exported `LinuxHost` region memfd (zero `unsafe`).
fn write_region_bytes(host: &LinuxHost, region_id: RegionId, offset: u64, bytes: &[u8]) {
    let exported = host
        .export_regions()
        .expect("export_regions")
        .into_iter()
        .find(|r| r.region_id == region_id)
        .expect("region must exist in LinuxHost");
    let file = File::from(exported.fd);
    file.write_all_at(bytes, exported.fd_offset + offset)
        .expect("write_all_at region memfd");
}

/// Safely read a little-endian `u64` at `offset` from an exported `LinuxHost` region memfd.
fn read_region_u64(host: &LinuxHost, region_id: RegionId, offset: u64) -> u64 {
    let exported = host
        .export_regions()
        .expect("export_regions")
        .into_iter()
        .find(|r| r.region_id == region_id)
        .expect("region must exist in LinuxHost");
    let file = File::from(exported.fd);
    let mut buf = [0u8; 8];
    file.read_exact_at(&mut buf, exported.fd_offset + offset)
        .expect("read_exact_at region memfd");
    u64::from_le_bytes(buf)
}

fn map_region(plat: &dyn Platform, space: SpaceId, guest_va: u64, region: RegionId, prot: Prot) {
    plat.map(
        space,
        GuestRange::new(guest_va, PAGE),
        MapSource::Extents(ExtentRun {
            region,
            offset: 0,
            len: PAGE,
        }),
        prot,
    )
    .expect("map_region");
}

struct BlueFixture {
    host: Arc<LinuxHost>,
    platform: Arc<SeccompTrapPlatform>,
    space_id: SpaceId,
    stub_pid: i32,
    vcpu_id: VcpuId,
    data_region_id: RegionId,
    regs: TargetRegs,
    fp_buf: Vec<u8>,
}

fn spawn_blue_and_run_trap1() -> BlueFixture {
    let reg = Arc::new(BackingRegistry::new());
    let host = Arc::new(LinuxHost::with_registry(Arc::clone(&reg)));
    let platform = Arc::new(
        SeccompTrapPlatform::with_registry_and_config(
            Arc::clone(&reg),
            SeccompTrapConfig::default().with_handover_lifeline_ns(LIFELINE_NS),
        )
        .expect("create Blue SeccompTrapPlatform"),
    );

    let code_region = host.alloc_backing(PAGE as usize).expect("code backing");
    let data_region = host.alloc_backing(PAGE as usize).expect("data backing");
    write_region_bytes(&host, code_region.id, 0, &guest_payload_bytes());

    let space_id = platform.new_address_space().expect("new_address_space");
    let stub_pid = platform.stub_pid(space_id).expect("stub_pid");
    map_region(&*platform, space_id, CODE_VA, code_region.id, RX);
    map_region(&*platform, space_id, DATA_VA, data_region.id, RW);

    let vcpu_id = platform
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu");

    let mut regs = init_guest_regs();
    assert_eq!(
        platform.run(vcpu_id, space_id, &mut regs),
        Ok(Exit::Syscall)
    );
    assert_eq!(guest_counter(&regs), 1);
    assert_eq!(read_region_u64(&host, data_region.id, 0), CANARY_A);

    let mut fp_buf = vec![0u8; platform.caps().fp_state.size as usize];
    platform
        .get_fp_state(vcpu_id, &mut fp_buf)
        .expect("get_fp_state on Blue");

    BlueFixture {
        host,
        platform,
        space_id,
        stub_pid,
        vcpu_id,
        data_region_id: data_region.id,
        regs,
        fp_buf,
    }
}

fn blue_config(handover_id: u64) -> BlueLiveStubHandoverConfig {
    BlueLiveStubHandoverConfig {
        build_id: 1,
        min_compatible_build: 1,
        schema_epoch: 1,
        job_id: JobId::new(1, 953),
        placement_epoch: PlacementEpoch(1),
        handover_id,
    }
}

// ============================================================================
// Test 1: Commit & Continue over real `UnixSocketHandoverTransport`
// ============================================================================

#[test]
fn commit_and_continue_live_stub_handover() {
    let blue = spawn_blue_and_run_trap1();
    let stub_pid = blue.stub_pid;
    let old_space_id = blue.space_id;
    let data_region_id = blue.data_region_id;
    let mut regs = blue.regs;
    let fp_buf = blue.fp_buf.clone();

    let reg_green = Arc::new(BackingRegistry::new());
    let host_green = Arc::new(LinuxHost::with_registry(Arc::clone(&reg_green)));
    let plat_green = Arc::new(
        SeccompTrapPlatform::with_registry_and_config(
            Arc::clone(&reg_green),
            SeccompTrapConfig::default().with_handover_lifeline_ns(LIFELINE_NS),
        )
        .expect("create Green SeccompTrapPlatform"),
    );

    let (mut blue_tx, mut green_rx) = UnixSocketHandoverTransport::pair().expect("transport pair");
    let mut blue_state = BlueLiveStubHandoverState::new(
        Arc::clone(&blue.platform),
        blue.space_id,
        Some(Arc::clone(&blue.host)),
        Some(blue.host.registry()),
    );

    let green_plat_bg = Arc::clone(&plat_green);
    let green_host_bg = Arc::clone(&host_green);
    let green_handle = thread::spawn(move || {
        let mut green_fence = PlacementEpochFence::new(PlacementEpoch(1));
        let green_injector = CrashInjector::none();
        handover_live_stub_green(
            &mut green_rx,
            &mut green_fence,
            &green_injector,
            GreenLiveStubHandoverConfig {
                green_build_id: 2,
                platform: green_plat_bg,
                linux_host: Some(green_host_bg),
                backing_registry: None,
                on_staged: Some(Box::new(move |staged| {
                    assert_eq!(staged.stub_pid(), stub_pid);
                    Ok(())
                })),
            },
        )
    });

    let mut blue_fence = PlacementEpochFence::new(PlacementEpoch(1));
    let blue_injector = CrashInjector::none();
    let blue_res = handover_live_stub_blue(
        &mut blue_state,
        &mut blue_tx,
        &mut blue_fence,
        &blue_injector,
        blue_config(1001),
    );
    let green_res = green_handle.join().expect("green thread panicked");

    // Verify Blue committed and retired without thawing.
    assert!(blue_res.outcome.commit_sent, "{blue_res:?}");
    assert!(blue_res.outcome.ack_received, "{blue_res:?}");
    assert!(blue_res.outcome.exited_without_thaw, "{blue_res:?}");
    assert!(!blue_res.outcome.rolled_back, "{blue_res:?}");
    assert!(!blue_res.outcome.guest_owned_by_blue, "{blue_res:?}");
    assert!(blue_res.outcome.error.is_none(), "{blue_res:?}");
    assert!(blue_res.handoff_cleanup_error.is_none(), "{blue_res:?}");
    assert_eq!(blue_res.exported_stub_fds, LIVE_STUB_FD_COUNT);
    assert_eq!(blue_res.exported_regions, 2);
    assert_eq!(blue_res.exported_device_fds, 0);
    assert!(blue_res.lock_checks_passed >= 3);
    assert!(blue_state.committed);
    assert!(!blue_state.exported);

    // Verify Green activated and owns the live stub.
    assert!(green_res.outcome.guest_owned_by_green, "{green_res:?}");
    assert!(green_res.outcome.resumed, "{green_res:?}");
    assert!(green_res.outcome.ack_sent, "{green_res:?}");
    assert!(!green_res.aborted, "{green_res:?}");
    assert!(green_res.outcome.error.is_none(), "{green_res:?}");
    assert_eq!(green_res.stub_pid, Some(stub_pid));
    assert_eq!(green_res.old_space_id, Some(old_space_id));
    assert_eq!(green_res.imported_region_ids.len(), 2);
    assert!(green_res.lock_checks_passed >= 4);
    let space_green = green_res
        .space_id
        .expect("Green must have activated SpaceId");

    // Drop Blue's platform, host, and handover state completely!
    drop(blue_state);
    drop(blue);

    // Continue executing guest payload on Green's activated SpaceId.
    let vcpu_green = plat_green
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu on Green");
    plat_green
        .set_fp_state(vcpu_green, &fp_buf)
        .expect("set_fp_state on Green");

    assert_eq!(
        plat_green.run(vcpu_green, space_green, &mut regs),
        Ok(Exit::Syscall)
    );
    assert_trap2_regs(&regs);
    assert_eq!(
        read_region_u64(&host_green, data_region_id, 8),
        CANARY_B,
        "Green's shared backing region must observe CANARY_B written by guest"
    );

    // Trap 3 on Green.
    assert_eq!(
        plat_green.run(vcpu_green, space_green, &mut regs),
        Ok(Exit::Syscall)
    );
    assert_eq!(guest_counter(&regs), 3);

    plat_green.destroy_vcpu(vcpu_green).expect("destroy_vcpu");
    plat_green
        .destroy_address_space(space_green)
        .expect("destroy_address_space");
}

// ============================================================================
// Test 2: Pre-Commit Crash-Injection Rollback
// ============================================================================

#[test]
fn live_stub_handover_pre_commit_crash_injection_rollback() {
    for (idx, crash_point) in [
        CrashPoint::BlueAfterReadyBeforeCommit,
        CrashPoint::GreenAfterReadyBeforeCommit,
    ]
    .into_iter()
    .enumerate()
    {
        let mut blue = spawn_blue_and_run_trap1();

        let reg_green = Arc::new(BackingRegistry::new());
        let host_green = Arc::new(LinuxHost::with_registry(Arc::clone(&reg_green)));
        let plat_green = Arc::new(
            SeccompTrapPlatform::with_registry_and_config(
                Arc::clone(&reg_green),
                SeccompTrapConfig::default().with_handover_lifeline_ns(LIFELINE_NS),
            )
            .expect("create Green SeccompTrapPlatform"),
        );

        let (mut blue_tx, mut green_rx) =
            UnixSocketHandoverTransport::pair().expect("transport pair");
        let mut blue_state = BlueLiveStubHandoverState::new(
            Arc::clone(&blue.platform),
            blue.space_id,
            Some(Arc::clone(&blue.host)),
            None,
        );

        let blue_injector = if crash_point == CrashPoint::BlueAfterReadyBeforeCommit {
            CrashInjector::at(crash_point)
        } else {
            CrashInjector::none()
        };
        let green_injector = if crash_point == CrashPoint::GreenAfterReadyBeforeCommit {
            CrashInjector::at(crash_point)
        } else {
            CrashInjector::none()
        };

        let green_plat_bg = Arc::clone(&plat_green);
        let green_host_bg = Arc::clone(&host_green);
        let green_handle = thread::spawn(move || {
            let mut green_fence = PlacementEpochFence::new(PlacementEpoch(1));
            handover_live_stub_green(
                &mut green_rx,
                &mut green_fence,
                &green_injector,
                GreenLiveStubHandoverConfig {
                    green_build_id: 2,
                    platform: green_plat_bg,
                    linux_host: Some(green_host_bg),
                    backing_registry: None,
                    on_staged: None,
                },
            )
        });

        let mut blue_fence = PlacementEpochFence::new(PlacementEpoch(1));
        let blue_res = handover_live_stub_blue(
            &mut blue_state,
            &mut blue_tx,
            &mut blue_fence,
            &blue_injector,
            blue_config(2000 + idx as u64),
        );
        let green_res = green_handle.join().expect("green thread panicked");

        // Green must abort cleanly without activating or leaking imported regions.
        assert!(
            green_res.aborted,
            "crash_point={crash_point:?}: {green_res:?}"
        );
        assert!(!green_res.outcome.guest_owned_by_green);
        assert!(!green_res.outcome.resumed);
        assert!(green_res.space_id.is_none());
        assert!(
            host_green
                .export_regions()
                .expect("export_regions on Green")
                .is_empty(),
            "Green must release all imported regions on pre-commit abort"
        );

        // Blue must roll back via `abort_space_handoff` and keep ownership.
        assert!(
            blue_res.outcome.rolled_back,
            "crash_point={crash_point:?}: {blue_res:?}"
        );
        assert!(blue_res.outcome.guest_owned_by_blue);
        assert!(!blue_res.outcome.commit_sent);
        assert!(blue_res.handoff_cleanup_error.is_none());
        assert!(!blue_state.exported);
        assert!(!blue_state.committed);

        // Drop Green completely and verify Blue's original SpaceId resumes cleanly!
        drop(plat_green);
        drop(host_green);

        assert_eq!(
            blue.platform
                .run(blue.vcpu_id, blue.space_id, &mut blue.regs),
            Ok(Exit::Syscall),
            "Blue must resume executing after {crash_point:?} rollback"
        );
        assert_trap2_regs(&blue.regs);
        assert_eq!(
            read_region_u64(&blue.host, blue.data_region_id, 8),
            CANARY_B
        );

        assert_eq!(
            blue.platform
                .run(blue.vcpu_id, blue.space_id, &mut blue.regs),
            Ok(Exit::Syscall)
        );
        assert_eq!(guest_counter(&blue.regs), 3);

        blue.platform
            .destroy_vcpu(blue.vcpu_id)
            .expect("destroy Blue vcpu");
        blue.platform
            .destroy_address_space(blue.space_id)
            .expect("destroy Blue space");
    }
}

// ============================================================================
// Test 3: Post-Commit Crash Safety & Malformed Envelope Validation
// ============================================================================

#[test]
fn live_stub_handover_post_commit_crash_safety_blue_after_commit_before_exit() {
    let blue = spawn_blue_and_run_trap1();
    let stub_pid = blue.stub_pid;
    let data_region_id = blue.data_region_id;
    let mut regs = blue.regs;
    let fp_buf = blue.fp_buf.clone();

    let reg_green = Arc::new(BackingRegistry::new());
    let host_green = Arc::new(LinuxHost::with_registry(Arc::clone(&reg_green)));
    let plat_green = Arc::new(
        SeccompTrapPlatform::with_registry_and_config(
            Arc::clone(&reg_green),
            SeccompTrapConfig::default().with_handover_lifeline_ns(LIFELINE_NS),
        )
        .expect("create Green SeccompTrapPlatform"),
    );

    let (mut blue_tx, mut green_rx) = UnixSocketHandoverTransport::pair().expect("transport pair");
    let mut blue_state = BlueLiveStubHandoverState::new(
        Arc::clone(&blue.platform),
        blue.space_id,
        Some(Arc::clone(&blue.host)),
        None,
    );

    let green_plat_bg = Arc::clone(&plat_green);
    let green_host_bg = Arc::clone(&host_green);
    let green_handle = thread::spawn(move || {
        let mut green_fence = PlacementEpochFence::new(PlacementEpoch(1));
        let green_injector = CrashInjector::none();
        handover_live_stub_green(
            &mut green_rx,
            &mut green_fence,
            &green_injector,
            GreenLiveStubHandoverConfig {
                green_build_id: 2,
                platform: green_plat_bg,
                linux_host: Some(green_host_bg),
                backing_registry: None,
                on_staged: None,
            },
        )
    });

    let mut blue_fence = PlacementEpochFence::new(PlacementEpoch(1));
    let blue_injector = CrashInjector::at(CrashPoint::BlueAfterCommitBeforeExit);
    let blue_res = handover_live_stub_blue(
        &mut blue_state,
        &mut blue_tx,
        &mut blue_fence,
        &blue_injector,
        blue_config(3001),
    );
    let green_res = green_handle.join().expect("green thread panicked");

    // Blue committed, never thawed, and called `commit_space_handoff`.
    assert!(blue_res.outcome.commit_sent, "{blue_res:?}");
    assert!(blue_res.outcome.exited_without_thaw, "{blue_res:?}");
    assert!(!blue_res.outcome.rolled_back, "{blue_res:?}");
    assert!(!blue_res.outcome.guest_owned_by_blue, "{blue_res:?}");
    assert!(blue_res.handoff_cleanup_error.is_none(), "{blue_res:?}");
    assert!(blue_state.committed);

    // Green activated and owns the live stub.
    assert!(green_res.outcome.guest_owned_by_green, "{green_res:?}");
    assert!(green_res.outcome.resumed, "{green_res:?}");
    assert_eq!(green_res.stub_pid, Some(stub_pid));
    let space_green = green_res
        .space_id
        .expect("Green must have activated SpaceId");

    // Drop Blue completely and verify Green continues executing cleanly.
    drop(blue_state);
    drop(blue);

    let vcpu_green = plat_green
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu on Green");
    plat_green
        .set_fp_state(vcpu_green, &fp_buf)
        .expect("set_fp_state on Green");

    assert_eq!(
        plat_green.run(vcpu_green, space_green, &mut regs),
        Ok(Exit::Syscall)
    );
    assert_trap2_regs(&regs);
    assert_eq!(read_region_u64(&host_green, data_region_id, 8), CANARY_B);

    plat_green.destroy_vcpu(vcpu_green).expect("destroy_vcpu");
    plat_green
        .destroy_address_space(space_green)
        .expect("destroy_address_space");
}

fn send_prepare_and_expect_green_reject(envelope: HandoverEnvelope, fds: Vec<OwnedFd>) {
    let reg_green = Arc::new(BackingRegistry::new());
    let plat_green = Arc::new(
        SeccompTrapPlatform::with_registry_and_config(
            Arc::clone(&reg_green),
            SeccompTrapConfig::default().with_handover_lifeline_ns(LIFELINE_NS),
        )
        .expect("create Green SeccompTrapPlatform"),
    );

    let (mut blue_tx, mut green_rx) = UnixSocketHandoverTransport::pair().expect("transport pair");
    let green_handle = thread::spawn(move || {
        let mut green_fence = PlacementEpochFence::new(PlacementEpoch(1));
        let green_injector = CrashInjector::none();
        handover_live_stub_green(
            &mut green_rx,
            &mut green_fence,
            &green_injector,
            GreenLiveStubHandoverConfig {
                green_build_id: 2,
                platform: plat_green,
                linux_host: None,
                backing_registry: None,
                on_staged: None,
            },
        )
    });

    blue_tx
        .send_message(&HandoverMessage::Prepare { envelope }, &fds)
        .expect("send Prepare");
    drop(fds);

    let (reply, _) = blue_tx.recv_message().expect("recv Reject");
    assert!(
        matches!(reply, HandoverMessage::Reject { .. }),
        "expected Reject, got {reply:?}"
    );

    let green_res = green_handle.join().expect("green thread panicked");
    assert!(green_res.outcome.rejected, "{green_res:?}");
    assert!(!green_res.outcome.guest_owned_by_green, "{green_res:?}");
    assert!(green_res.space_id.is_none());
}

fn base_metadata(handover_id: u64) -> HandoverMetadata {
    HandoverMetadata {
        build_id: 1,
        min_compatible_build: 1,
        schema_epoch: 1,
        job_id: JobId::new(1, 953),
        placement_epoch: PlacementEpoch(1),
        handover_id,
    }
}

#[test]
fn live_stub_handover_malformed_envelope_and_abi_digest_rejections() {
    // 1. Truncated inline metadata.
    let truncated_env = HandoverEnvelope {
        metadata: base_metadata(4001),
        tables: Vec::new(),
        extents: Vec::new(),
        external_fds: Vec::new(),
        manifest_id: None,
        inline_payload: rvisor_protocol::magic::LIVE_STUB_HANDOVER_INLINE_MAGIC.to_vec(),
        expected_fd_count: 0,
    };
    send_prepare_and_expect_green_reject(truncated_env, Vec::new());

    // 2. Missing `live_stub_export_v1` extent.
    let valid_inline = LiveStubHandoverInlineMeta {
        stub_fd_count: LIVE_STUB_FD_COUNT as u32,
        regions: Vec::new(),
        device_fd_count: 0,
    }
    .encode()
    .expect("encode inline");
    let missing_extent_env = HandoverEnvelope {
        metadata: base_metadata(4002),
        tables: Vec::new(),
        extents: Vec::new(),
        external_fds: Vec::new(),
        manifest_id: None,
        inline_payload: valid_inline.clone(),
        expected_fd_count: 0,
    };
    send_prepare_and_expect_green_reject(missing_extent_env, Vec::new());

    // 3. Truncated `LiveStubExportV1` extent payload.
    let bad_export_fd = create_payload_fd(b"RVST-truncated").expect("create_payload_fd");
    let truncated_export_env = HandoverEnvelope {
        metadata: base_metadata(4003),
        tables: Vec::new(),
        extents: vec![ExtentPayloadDescriptor {
            object_id: 1,
            label: EXTENT_LABEL_LIVE_STUB_EXPORT.to_owned(),
            byte_len: 14,
            fd_index: 0,
            sha256: None,
        }],
        external_fds: Vec::new(),
        manifest_id: None,
        inline_payload: valid_inline.clone(),
        expected_fd_count: 1,
    };
    send_prepare_and_expect_green_reject(truncated_export_env, vec![bad_export_fd]);

    // Build a real exported space to test ABI digest mismatch & duplicate logical_id.
    let blue = spawn_blue_and_run_trap1();
    let (mut real_export, real_fds) = blue
        .platform
        .export_space_live(blue.space_id)
        .expect("export_space_live");

    // 4. Duplicate `logical_id` in `live_stub_fd` external descriptors.
    {
        let export_bytes = real_export.to_bytes();
        let export_fd = create_payload_fd(&export_bytes).expect("create_payload_fd");
        let mut fds = vec![export_fd];
        let mut external_fds = Vec::new();
        for idx in 0..LIVE_STUB_FD_COUNT {
            let dummy = create_payload_fd(&[idx as u8]).expect("dummy fd");
            fds.push(dummy);
            external_fds.push(ExternalFdDescriptor {
                kind: ExternalFdKind::CustomPipe,
                logical_id: 0, // duplicate logical_id!
                label: EXTERNAL_FD_LABEL_LIVE_STUB_FD.to_owned(),
                fd_index: (idx + 1) as u32,
            });
        }
        let dup_fd_env = HandoverEnvelope {
            metadata: base_metadata(4004),
            tables: Vec::new(),
            extents: vec![ExtentPayloadDescriptor {
                object_id: real_export.old_space_id,
                label: EXTENT_LABEL_LIVE_STUB_EXPORT.to_owned(),
                byte_len: export_bytes.len() as u64,
                fd_index: 0,
                sha256: None,
            }],
            external_fds,
            manifest_id: None,
            inline_payload: valid_inline.clone(),
            expected_fd_count: fds.len() as u32,
        };
        send_prepare_and_expect_green_reject(dup_fd_env, fds);
    }

    // 5. Unexpected non-empty `envelope.tables`.
    {
        let export_bytes = real_export.to_bytes();
        let export_fd = create_payload_fd(&export_bytes).expect("create_payload_fd");
        let table_fd = create_payload_fd(b"unexpected-table").expect("table fd");
        let mut fds = vec![export_fd, table_fd];
        let mut external_fds = Vec::new();
        for idx in 0..LIVE_STUB_FD_COUNT {
            let dummy = create_payload_fd(&[idx as u8]).expect("dummy fd");
            let fd_index = fds.len() as u32;
            fds.push(dummy);
            external_fds.push(ExternalFdDescriptor {
                kind: ExternalFdKind::CustomPipe,
                logical_id: idx as u32,
                label: EXTERNAL_FD_LABEL_LIVE_STUB_FD.to_owned(),
                fd_index,
            });
        }
        let unexpected_tables_env = HandoverEnvelope {
            metadata: base_metadata(4005),
            tables: vec![TableImageDescriptor {
                table_name: "Task".to_owned(),
                schema_epoch: 1,
                schema_digest: 0x1234,
                byte_len: 16,
                fd_index: 1,
            }],
            extents: vec![ExtentPayloadDescriptor {
                object_id: real_export.old_space_id,
                label: EXTENT_LABEL_LIVE_STUB_EXPORT.to_owned(),
                byte_len: export_bytes.len() as u64,
                fd_index: 0,
                sha256: None,
            }],
            external_fds,
            manifest_id: None,
            inline_payload: valid_inline.clone(),
            expected_fd_count: fds.len() as u32,
        };
        send_prepare_and_expect_green_reject(unexpected_tables_env, fds);
    }

    // 6. Unknown extent label alongside the required `live_stub_export_v1` extent.
    {
        let export_bytes = real_export.to_bytes();
        let export_fd = create_payload_fd(&export_bytes).expect("create_payload_fd");
        let extra_extent_fd = create_payload_fd(b"extra-extent").expect("extra extent fd");
        let mut fds = vec![export_fd, extra_extent_fd];
        let mut external_fds = Vec::new();
        for idx in 0..LIVE_STUB_FD_COUNT {
            let dummy = create_payload_fd(&[idx as u8]).expect("dummy fd");
            let fd_index = fds.len() as u32;
            fds.push(dummy);
            external_fds.push(ExternalFdDescriptor {
                kind: ExternalFdKind::CustomPipe,
                logical_id: idx as u32,
                label: EXTERNAL_FD_LABEL_LIVE_STUB_FD.to_owned(),
                fd_index,
            });
        }
        let unknown_extent_env = HandoverEnvelope {
            metadata: base_metadata(4006),
            tables: Vec::new(),
            extents: vec![
                ExtentPayloadDescriptor {
                    object_id: real_export.old_space_id,
                    label: EXTENT_LABEL_LIVE_STUB_EXPORT.to_owned(),
                    byte_len: export_bytes.len() as u64,
                    fd_index: 0,
                    sha256: None,
                },
                ExtentPayloadDescriptor {
                    object_id: 99,
                    label: "unknown_extent_label".to_owned(),
                    byte_len: 12,
                    fd_index: 1,
                    sha256: None,
                },
            ],
            external_fds,
            manifest_id: None,
            inline_payload: valid_inline.clone(),
            expected_fd_count: fds.len() as u32,
        };
        send_prepare_and_expect_green_reject(unknown_extent_env, fds);
    }

    // 7. Unknown external FD label alongside the required `live_stub_fd` descriptors.
    {
        let export_bytes = real_export.to_bytes();
        let export_fd = create_payload_fd(&export_bytes).expect("create_payload_fd");
        let mut fds = vec![export_fd];
        let mut external_fds = Vec::new();
        for idx in 0..LIVE_STUB_FD_COUNT {
            let dummy = create_payload_fd(&[idx as u8]).expect("dummy fd");
            let fd_index = fds.len() as u32;
            fds.push(dummy);
            external_fds.push(ExternalFdDescriptor {
                kind: ExternalFdKind::CustomPipe,
                logical_id: idx as u32,
                label: EXTERNAL_FD_LABEL_LIVE_STUB_FD.to_owned(),
                fd_index,
            });
        }
        let extra_ext_fd = create_payload_fd(b"extra-ext-fd").expect("extra ext fd");
        let extra_fd_index = fds.len() as u32;
        fds.push(extra_ext_fd);
        external_fds.push(ExternalFdDescriptor {
            kind: ExternalFdKind::CustomPipe,
            logical_id: 0,
            label: "unknown_external_fd_label".to_owned(),
            fd_index: extra_fd_index,
        });
        let unknown_ext_fd_env = HandoverEnvelope {
            metadata: base_metadata(4007),
            tables: Vec::new(),
            extents: vec![ExtentPayloadDescriptor {
                object_id: real_export.old_space_id,
                label: EXTENT_LABEL_LIVE_STUB_EXPORT.to_owned(),
                byte_len: export_bytes.len() as u64,
                fd_index: 0,
                sha256: None,
            }],
            external_fds,
            manifest_id: None,
            inline_payload: valid_inline.clone(),
            expected_fd_count: fds.len() as u32,
        };
        send_prepare_and_expect_green_reject(unknown_ext_fd_env, fds);
    }

    // 8. Unconsumed trailing FD in `fd_slots`.
    {
        let export_bytes = real_export.to_bytes();
        let export_fd = create_payload_fd(&export_bytes).expect("create_payload_fd");
        let mut fds = vec![export_fd];
        let mut external_fds = Vec::new();
        for idx in 0..LIVE_STUB_FD_COUNT {
            let dummy = create_payload_fd(&[idx as u8]).expect("dummy fd");
            let fd_index = fds.len() as u32;
            fds.push(dummy);
            external_fds.push(ExternalFdDescriptor {
                kind: ExternalFdKind::CustomPipe,
                logical_id: idx as u32,
                label: EXTERNAL_FD_LABEL_LIVE_STUB_FD.to_owned(),
                fd_index,
            });
        }
        fds.push(create_payload_fd(b"unreferenced-fd").expect("unreferenced fd"));
        let unconsumed_fd_env = HandoverEnvelope {
            metadata: base_metadata(4008),
            tables: Vec::new(),
            extents: vec![ExtentPayloadDescriptor {
                object_id: real_export.old_space_id,
                label: EXTENT_LABEL_LIVE_STUB_EXPORT.to_owned(),
                byte_len: export_bytes.len() as u64,
                fd_index: 0,
                sha256: None,
            }],
            external_fds,
            manifest_id: None,
            inline_payload: valid_inline.clone(),
            expected_fd_count: fds.len() as u32,
        };
        send_prepare_and_expect_green_reject(unconsumed_fd_env, fds);
    }

    // 9. ABI digest mismatch in `LiveStubExportV1`.
    {
        real_export.stub_abi_digest[0] ^= 0xFF;
        let bad_digest_bytes = real_export.to_bytes();
        // Sanity check that `from_bytes` succeeds and our digest check catches it.
        assert!(LiveStubExportV1::from_bytes(&bad_digest_bytes).is_ok());

        let export_fd = create_payload_fd(&bad_digest_bytes).expect("create_payload_fd");
        let mut fds = Vec::with_capacity(1 + real_fds.len());
        fds.push(export_fd);
        let mut external_fds = Vec::new();
        for (idx, fd) in real_fds.into_iter().enumerate() {
            fds.push(fd);
            external_fds.push(ExternalFdDescriptor {
                kind: ExternalFdKind::CustomPipe,
                logical_id: idx as u32,
                label: EXTERNAL_FD_LABEL_LIVE_STUB_FD.to_owned(),
                fd_index: (idx + 1) as u32,
            });
        }
        let bad_digest_env = HandoverEnvelope {
            metadata: base_metadata(4009),
            tables: Vec::new(),
            extents: vec![ExtentPayloadDescriptor {
                object_id: real_export.old_space_id,
                label: EXTENT_LABEL_LIVE_STUB_EXPORT.to_owned(),
                byte_len: bad_digest_bytes.len() as u64,
                fd_index: 0,
                sha256: None,
            }],
            external_fds,
            manifest_id: None,
            inline_payload: valid_inline,
            expected_fd_count: fds.len() as u32,
        };
        send_prepare_and_expect_green_reject(bad_digest_env, fds);
    }

    blue.platform
        .abort_space_handoff(blue.space_id)
        .expect("abort_space_handoff");
    blue.platform
        .destroy_vcpu(blue.vcpu_id)
        .expect("destroy_vcpu");
    blue.platform
        .destroy_address_space(blue.space_id)
        .expect("destroy_address_space");
}
