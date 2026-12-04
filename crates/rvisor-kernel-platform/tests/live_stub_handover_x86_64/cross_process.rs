use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::process::Command;
use std::sync::{Arc, Barrier};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::Arch;
use rvisor_kernel_arch::x86_64::X86_64;
use rvisor_kernel_core::{
    Exit, ExtentRun, GuestRange, Host, MapSource, Platform, PlatformError, Prot, RegionId,
    VcpuConfig, VcpuId,
};
use rvisor_kernel_platform::{
    BackingRegistry, ExportedRegion, LIVE_STUB_FD_COUNT, LinuxHost, LiveStubExportV1, RegionKind,
    SeccompTrapConfig, SeccompTrapPlatform,
};

use crate::helpers::*;

// ---------------------------------------------------------------------------
// Test 3: Pre-Commit abort rolls back cleanly on Blue, then commits to Green
// ---------------------------------------------------------------------------

#[test]
fn pre_commit_abort_rolls_back_cleanly_on_blue() {
    let _guard = fd_shared();

    let reg_blue = Arc::new(BackingRegistry::new());
    let host_blue = LinuxHost::with_registry(Arc::clone(&reg_blue));
    let plat_blue = SeccompTrapPlatform::with_registry_and_config(
        Arc::clone(&reg_blue),
        SeccompTrapConfig::default().with_handover_lifeline_ns(LIFELINE_NS),
    )
    .expect("create Blue platform");

    let code_region = host_blue.alloc_backing(PAGE as usize).expect("code");
    let data_region = host_blue.alloc_backing(PAGE as usize).expect("data");
    write_bytes(code_region.base, GUEST_PAYLOAD);

    let space_blue = plat_blue.new_address_space().expect("space");
    map_region(&plat_blue, space_blue, CODE_VA, code_region.id, RX);
    map_region(&plat_blue, space_blue, DATA_VA, data_region.id, RW);

    let vcpu_blue = plat_blue
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("vcpu");

    let mut regs = X86_64::init_user_regs(CODE_VA, DATA_VA + PAGE);
    regs.rdi = DATA_VA;
    regs.rsi = CANARY_A;
    regs.r12 = 0;
    regs.r14 = CANARY_B;

    assert_eq!(
        plat_blue.run(vcpu_blue, space_blue, &mut regs),
        Ok(Exit::Syscall)
    );
    assert_eq!(regs.r12, 1);

    // Export on Blue -> space is now fenced.
    let (export, export_fds) = plat_blue
        .export_space_live(space_blue)
        .expect("export_space_live");

    // Verify fence rejects run/map/protect/unmap/destroy/get_fp_state/duplicate export with EBUSY.
    let ebusy = PlatformError::Backend(Errno::EBUSY.raw());
    assert_eq!(plat_blue.run(vcpu_blue, space_blue, &mut regs), Err(ebusy));
    assert_eq!(
        plat_blue.protect(space_blue, GuestRange::new(DATA_VA, PAGE), Prot::READ),
        Err(ebusy)
    );
    assert_eq!(
        plat_blue.unmap(space_blue, GuestRange::new(DATA_VA, PAGE)),
        Err(ebusy)
    );
    assert_eq!(
        plat_blue.map(
            space_blue,
            GuestRange::new(DATA_VA + PAGE, PAGE),
            MapSource::Extents(ExtentRun {
                region: data_region.id,
                offset: 0,
                len: PAGE,
            }),
            RW,
        ),
        Err(ebusy)
    );
    assert_eq!(plat_blue.destroy_address_space(space_blue), Err(ebusy));
    assert_eq!(plat_blue.export_space_live(space_blue).err(), Some(ebusy));
    let mut fp_buf = vec![0u8; plat_blue.caps().fp_state.size as usize];
    assert_eq!(plat_blue.get_fp_state(vcpu_blue, &mut fp_buf), Err(ebusy));

    // Stage on Green, then drop StagedLiveSpace WITHOUT activating.
    let plat_green_aborted = SeccompTrapPlatform::with_registry_and_config(
        Arc::new(BackingRegistry::new()),
        SeccompTrapConfig::default().with_handover_lifeline_ns(LIFELINE_NS),
    )
    .expect("Green platform");
    let staged = plat_green_aborted
        .import_space_live(&export, export_fds)
        .expect("import_space_live");
    drop(staged);
    drop(plat_green_aborted);

    // Roll back on Blue and resume Trap 2 cleanly.
    plat_blue
        .abort_space_handoff(space_blue)
        .expect("abort_space_handoff");

    assert_eq!(
        plat_blue.run(vcpu_blue, space_blue, &mut regs),
        Ok(Exit::Syscall)
    );
    assert_eq!(regs.r12, 2);
    assert_eq!(regs.r13, CANARY_A);
    assert_eq!(regs.r15, CANARY_A);
    assert_eq!(read_u64(data_region.base, 8), CANARY_B);

    // Second export -> commit -> activate on Green -> Trap 3 completes cleanly.
    let (export2, export_fds2) = plat_blue
        .export_space_live(space_blue)
        .expect("second export_space_live");
    let plat_green = SeccompTrapPlatform::with_registry_and_config(
        Arc::new(BackingRegistry::new()),
        SeccompTrapConfig::default().with_handover_lifeline_ns(LIFELINE_NS),
    )
    .expect("second Green platform");
    let staged2 = plat_green
        .import_space_live(&export2, export_fds2)
        .expect("second import_space_live");
    plat_blue
        .commit_space_handoff(space_blue)
        .expect("commit_space_handoff");
    let space_green = staged2.activate(&plat_green).expect("activate_live_space");
    drop(plat_blue);
    drop(host_blue);

    let vcpu_green = plat_green
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("Green vcpu");
    assert_eq!(
        plat_green.run(vcpu_green, space_green, &mut regs),
        Ok(Exit::Syscall)
    );
    assert_eq!(regs.r12, 3);

    plat_green.destroy_vcpu(vcpu_green).expect("destroy_vcpu");
    plat_green
        .destroy_address_space(space_green)
        .expect("destroy_address_space");
}

// ---------------------------------------------------------------------------
// Test 5: Cross-process Blue exit survival, lifeline EOF auto-exit, validation
// ---------------------------------------------------------------------------

const ENV_CHILD_MODE: &str = "RVISOR_LIVE_HANDOVER_X86_CHILD";
const ENV_CHILD_SOCK: &str = "RVISOR_LIVE_HANDOVER_X86_SOCK_FD";

fn run_blue_child_survive(sock: UnixStream) -> ! {
    let reg = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&reg));
    let plat = SeccompTrapPlatform::with_registry_and_config(
        Arc::clone(&reg),
        SeccompTrapConfig::default().with_handover_lifeline_ns(LIFELINE_NS),
    )
    .expect("child Blue platform");

    let code_region = host.alloc_backing(PAGE as usize).expect("child code");
    let data_region = host.alloc_backing(PAGE as usize).expect("child data");
    write_bytes(code_region.base, GUEST_PAYLOAD);

    let space = plat.new_address_space().expect("child space");
    map_region(&plat, space, CODE_VA, code_region.id, RX);
    map_region(&plat, space, DATA_VA, data_region.id, RW);

    let vcpu = plat
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("child vcpu");

    let mut regs = X86_64::init_user_regs(CODE_VA, DATA_VA + PAGE);
    regs.rdi = DATA_VA;
    regs.rsi = CANARY_A;
    regs.r12 = 0;
    regs.r14 = CANARY_B;

    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(regs.r12, 1);

    let (export, export_fds) = plat.export_space_live(space).expect("child export");
    let export_bytes = export.to_bytes();

    let regions = host.export_regions().expect("child export_regions");
    let data_er = regions
        .into_iter()
        .find(|r| r.region_id == data_region.id)
        .expect("data exported region");

    let mut payload = Vec::with_capacity(4 + export_bytes.len() + 16);
    payload.extend_from_slice(&(export_bytes.len() as u32).to_le_bytes());
    payload.extend_from_slice(&export_bytes);
    payload.extend_from_slice(&regs.rip.to_le_bytes());
    payload.extend_from_slice(&regs.rsp.to_le_bytes());

    let mut raw_fds: Vec<RawFd> = export_fds.iter().map(AsRawFd::as_raw_fd).collect();
    raw_fds.push(data_er.fd.as_raw_fd());
    send_msg_with_fds(&sock, &payload, &raw_fds);
    drop(export_fds);
    drop(data_er);

    // Wait for Green's 1-byte COMMIT signal, then commit and exit immediately.
    let (ack, _) = recv_msg_with_fds(&sock, 0);
    assert_eq!(ack, b"C");
    plat.commit_space_handoff(space)
        .expect("child commit_space_handoff");
    drop(plat);
    drop(host);
    std::process::exit(0);
}

fn run_blue_child_orphan(sock: UnixStream) -> ! {
    let reg = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&reg));
    let plat = SeccompTrapPlatform::with_registry_and_config(
        Arc::clone(&reg),
        SeccompTrapConfig::default().with_handover_lifeline_ns(ORPHAN_LIFELINE_NS),
    )
    .expect("orphan child Blue platform");

    let code_region = host.alloc_backing(PAGE as usize).expect("orphan code");
    let data_region = host.alloc_backing(PAGE as usize).expect("orphan data");
    write_bytes(code_region.base, GUEST_PAYLOAD);

    let space = plat.new_address_space().expect("orphan space");
    let stub_pid = plat.stub_pid(space).expect("orphan stub_pid");
    map_region(&plat, space, CODE_VA, code_region.id, RX);
    map_region(&plat, space, DATA_VA, data_region.id, RW);

    let vcpu = plat
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("orphan vcpu");
    let mut regs = X86_64::init_user_regs(CODE_VA, DATA_VA + PAGE);
    regs.rdi = DATA_VA;
    regs.rsi = CANARY_A;
    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));

    // Send ONLY the stub's pidfd (NOT parent_sock!) to parent, then wait to be SIGKILLed.
    let stub_pidfd = pidfd_open(stub_pid);
    send_msg_with_fds(&sock, &stub_pid.to_le_bytes(), &[stub_pidfd.as_raw_fd()]);
    drop(stub_pidfd);
    let _ = recv_msg_with_fds(&sock, 0);
    std::process::exit(0);
}

fn spawn_blue_child(mode: &str) -> (UnixStream, ChildGuard) {
    let (parent_sock, child_sock) = UnixStream::pair().expect("UnixStream::pair");
    let inheritable = dup_inheritable(child_sock.as_raw_fd());
    let exe = std::env::current_exe().expect("current_exe");
    let child = Command::new(exe)
        .arg("--exact")
        .arg(
            "cross_process::cross_process_blue_exit_survives_lifeline_kills_orphan_and_validation_rejects",
        )
        .arg("--nocapture")
        .env(ENV_CHILD_MODE, mode)
        .env(ENV_CHILD_SOCK, inheritable.as_raw_fd().to_string())
        .spawn()
        .expect("spawn Blue child");
    drop(inheritable);
    drop(child_sock);
    (parent_sock, ChildGuard::new(child))
}

#[test]
fn cross_process_blue_exit_survives_lifeline_kills_orphan_and_validation_rejects() {
    if let Ok(mode) = std::env::var(ENV_CHILD_MODE) {
        let fd: RawFd = std::env::var(ENV_CHILD_SOCK)
            .expect("child sock env")
            .parse()
            .expect("parse sock fd");
        // SAFETY: Parent passed this open inheritable UnixStream fd in `ENV_CHILD_SOCK`.
        let sock = unsafe { UnixStream::from_raw_fd(fd) };
        match mode.as_str() {
            "survive" => run_blue_child_survive(sock),
            "orphan" => run_blue_child_orphan(sock),
            other => panic!("unexpected child mode: {other}"),
        }
    }

    let _guard = fd_shared();

    // --- Sub-case A: Cross-process Blue exit survival ---
    {
        let (sock, mut child) = spawn_blue_child("survive");
        let (payload, mut recv_fds) = recv_msg_with_fds(&sock, LIVE_STUB_FD_COUNT + 1);
        let data_fd = recv_fds.pop().unwrap();

        let export_len = u32::from_le_bytes(payload[0..4].try_into().unwrap()) as usize;
        let export =
            LiveStubExportV1::from_bytes(&payload[4..4 + export_len]).expect("decode child export");
        let rip = u64::from_le_bytes(payload[4 + export_len..12 + export_len].try_into().unwrap());
        let rsp = u64::from_le_bytes(
            payload[12 + export_len..20 + export_len]
                .try_into()
                .unwrap(),
        );

        let reg_green = Arc::new(BackingRegistry::new());
        let host_green = LinuxHost::with_registry(Arc::clone(&reg_green));
        let data_imported = host_green
            .import_region(ExportedRegion {
                region_id: RegionId(9001),
                kind: RegionKind::SharedMemfd,
                fd_offset: 0,
                len: PAGE,
                source_id: None,
                fd: data_fd,
            })
            .expect("import data region");

        let plat_green = SeccompTrapPlatform::with_registry_and_config(
            Arc::clone(&reg_green),
            SeccompTrapConfig::default().with_handover_lifeline_ns(LIFELINE_NS),
        )
        .expect("Green platform");

        let staged = plat_green
            .import_space_live(&export, recv_fds)
            .expect("import_space_live from Blue child");

        // Tell Blue child to Commit and exit, then wait for Blue child to exit completely!
        send_msg_with_fds(&sock, b"C", &[]);
        child.wait_success();

        // Activate on Green after Blue process is completely gone.
        let space_green = staged.activate(&plat_green).expect("activate on Green");
        let vcpu_green = plat_green
            .new_vcpu(&VcpuConfig {
                id: VcpuId(1),
                cpu_features: Default::default(),
            })
            .expect("Green vcpu");

        let mut regs = X86_64::init_user_regs(rip, rsp);
        regs.rdi = DATA_VA;
        regs.r12 = 1;
        regs.r14 = CANARY_B;

        assert_eq!(
            plat_green.run(vcpu_green, space_green, &mut regs),
            Ok(Exit::Syscall)
        );
        assert_eq!(regs.r12, 2);
        assert_eq!(regs.r13, CANARY_A);
        assert_eq!(read_u64(data_imported.base, 8), CANARY_B);

        plat_green.destroy_vcpu(vcpu_green).expect("destroy_vcpu");
        plat_green
            .destroy_address_space(space_green)
            .expect("destroy_address_space");
    }

    // --- Sub-case B: Lifeline kills orphaned stub promptly when Blue is SIGKILLed ---
    {
        let (sock, mut child) = spawn_blue_child("orphan");
        let (pid_bytes, mut fds) = recv_msg_with_fds(&sock, 1);
        let stub_pid = i32::from_le_bytes(pid_bytes.try_into().unwrap());
        let stub_pidfd = fds.pop().unwrap();

        assert!(
            !poll_in(stub_pidfd.as_raw_fd(), 0),
            "stub {stub_pid} must be alive before Blue is killed"
        );

        child.kill_and_wait();
        let exited = poll_in(stub_pidfd.as_raw_fd(), 2_000_000_000);
        assert!(
            exited,
            "orphaned stub {stub_pid} must exit via lifeline within 2s after Blue SIGKILL"
        );
    }

    // --- Sub-case C: Post-commit drop of StagedLiveSpace triggers lifeline EOF auto-exit ---
    {
        let plat_blue = SeccompTrapPlatform::with_registry_and_config(
            Arc::new(BackingRegistry::new()),
            SeccompTrapConfig::default().with_handover_lifeline_ns(ORPHAN_LIFELINE_NS),
        )
        .expect("Blue");
        let space_blue = plat_blue.new_address_space().expect("space");
        let stub_pid = plat_blue.stub_pid(space_blue).expect("stub_pid");
        let stub_pidfd = pidfd_open(stub_pid);

        let (export, export_fds) = plat_blue
            .export_space_live(space_blue)
            .expect("export_space_live");
        let plat_green = SeccompTrapPlatform::with_registry_and_config(
            Arc::new(BackingRegistry::new()),
            SeccompTrapConfig::default().with_handover_lifeline_ns(ORPHAN_LIFELINE_NS),
        )
        .expect("Green");
        let staged = plat_green
            .import_space_live(&export, export_fds)
            .expect("import_space_live");

        // Commit on Blue (drops Blue's copy of parent_sock without killing the stub).
        plat_blue
            .commit_space_handoff(space_blue)
            .expect("commit_space_handoff");
        drop(plat_blue);
        assert!(
            !poll_in(stub_pidfd.as_raw_fd(), 0),
            "stub must stay alive while Green holds StagedLiveSpace"
        );

        // Dropping StagedLiveSpace closes the last copy of parent_sock -> stub exits on EOF!
        drop(staged);
        drop(plat_green);
        assert!(
            poll_in(stub_pidfd.as_raw_fd(), 2_000_000_000),
            "stub must exit automatically on socket EOF after last parent_sock closes"
        );
    }

    // --- Sub-case D: Validation & security rejections ---
    {
        // 1. `handover_lifeline_ns == 0` refuses export with Unsupported.
        let plat_nolife = SeccompTrapPlatform::with_registry_and_config(
            Arc::new(BackingRegistry::new()),
            SeccompTrapConfig::default(),
        )
        .expect("no-lifeline platform");
        let space_nolife = plat_nolife.new_address_space().expect("space");
        assert_eq!(
            plat_nolife.export_space_live(space_nolife).err(),
            Some(PlatformError::Unsupported)
        );
        plat_nolife
            .destroy_address_space(space_nolife)
            .expect("destroy");

        // 2. Active-vCPU export refusal (EBUSY).
        let reg_act = Arc::new(BackingRegistry::new());
        let host_act = LinuxHost::with_registry(Arc::clone(&reg_act));
        let plat_act = Arc::new(
            SeccompTrapPlatform::with_registry_and_config(
                Arc::clone(&reg_act),
                SeccompTrapConfig::default().with_handover_lifeline_ns(LIFELINE_NS),
            )
            .expect("active-vcpu platform"),
        );
        let spin_region = host_act.alloc_backing(PAGE as usize).expect("spin");
        write_bytes(spin_region.base, SPIN_PAYLOAD);
        let space_act = plat_act.new_address_space().expect("space");
        map_region(&*plat_act, space_act, CODE_VA, spin_region.id, RX);
        let vcpu_act = plat_act
            .new_vcpu(&VcpuConfig {
                id: VcpuId(1),
                cpu_features: Default::default(),
            })
            .expect("vcpu");

        let plat_runner = Arc::clone(&plat_act);
        let started = Arc::new(Barrier::new(2));
        let started_bg = Arc::clone(&started);
        let handle = std::thread::spawn(move || {
            let mut regs = X86_64::init_user_regs(CODE_VA, CODE_VA + PAGE);
            started_bg.wait();
            plat_runner.run(vcpu_act, space_act, &mut regs)
        });

        started.wait();
        // Give the runner thread a moment to enter the guest spin loop before exporting.
        std::thread::sleep(std::time::Duration::from_millis(10));
        let exp_err = plat_act.export_space_live(space_act).err();
        plat_act.kick(vcpu_act).expect("kick spinning vCPU");
        assert_eq!(handle.join().expect("join"), Ok(Exit::Kicked));
        assert_eq!(
            exp_err,
            Some(PlatformError::Backend(Errno::EBUSY.raw())),
            "export must return EBUSY while a vCPU is active"
        );
        plat_act.destroy_vcpu(vcpu_act).expect("destroy_vcpu");
        plat_act
            .destroy_address_space(space_act)
            .expect("destroy_address_space");

        // 3. Import rejections: wrong version/arch/digest/fd-count/empty-slots.
        let plat_blue = SeccompTrapPlatform::with_registry_and_config(
            Arc::new(BackingRegistry::new()),
            SeccompTrapConfig::default().with_handover_lifeline_ns(LIFELINE_NS),
        )
        .expect("Blue");
        let space_blue = plat_blue.new_address_space().expect("space");
        let (export, export_fds) = plat_blue
            .export_space_live(space_blue)
            .expect("export_space_live");

        let plat_green = SeccompTrapPlatform::with_registry_and_config(
            Arc::new(BackingRegistry::new()),
            SeccompTrapConfig::default().with_handover_lifeline_ns(LIFELINE_NS),
        )
        .expect("Green");

        let dup_all = |src: &[OwnedFd]| -> Vec<OwnedFd> {
            src.iter().map(|fd| dup_cloexec(fd.as_raw_fd())).collect()
        };

        // Wrong FD count.
        let mut short_fds = dup_all(&export_fds);
        short_fds.pop();
        assert_eq!(
            plat_green.import_space_live(&export, short_fds).err(),
            Some(PlatformError::InvalidArgument)
        );

        // Wrong version.
        let mut bad_ver = export.clone();
        bad_ver.version = 99;
        assert_eq!(
            plat_green
                .import_space_live(&bad_ver, dup_all(&export_fds))
                .err(),
            Some(PlatformError::InvalidArgument)
        );

        // Wrong arch (arm64 tag = 1).
        let mut bad_arch = export.clone();
        bad_arch.arch = 1;
        assert_eq!(
            plat_green
                .import_space_live(&bad_arch, dup_all(&export_fds))
                .err(),
            Some(PlatformError::InvalidArgument)
        );

        // Empty slots.
        let mut bad_slots = export.clone();
        bad_slots.slots.clear();
        assert_eq!(
            plat_green
                .import_space_live(&bad_slots, dup_all(&export_fds))
                .err(),
            Some(PlatformError::InvalidArgument)
        );

        // Wrong ABI digest.
        let mut bad_digest = export;
        bad_digest.stub_abi_digest[0] ^= 0xFF;
        assert_eq!(
            plat_green.import_space_live(&bad_digest, export_fds).err(),
            Some(PlatformError::InvalidArgument)
        );

        plat_blue
            .abort_space_handoff(space_blue)
            .expect("abort_space_handoff");
        plat_blue
            .destroy_address_space(space_blue)
            .expect("destroy_address_space");
    }
}

// ---------------------------------------------------------------------------
// Test 6: Zero fd or process leaks after handover + teardown
// ---------------------------------------------------------------------------

#[test]
fn no_fd_or_process_leaks_after_handover_teardown() {
    let _guard = fd_exclusive();

    // Warm up process-global spawner + sealed code memfd before taking the fd baseline.
    {
        let warmup = SeccompTrapPlatform::with_registry(Arc::new(BackingRegistry::new()))
            .expect("warmup platform");
        let s = warmup.new_address_space().expect("warmup space");
        warmup.destroy_address_space(s).expect("destroy warmup");
    }

    let before = open_fds();

    let stub_pidfd = {
        let reg_blue = Arc::new(BackingRegistry::new());
        let host_blue = LinuxHost::with_registry(Arc::clone(&reg_blue));
        let plat_blue = SeccompTrapPlatform::with_registry_and_config(
            Arc::clone(&reg_blue),
            SeccompTrapConfig::default().with_handover_lifeline_ns(LIFELINE_NS),
        )
        .expect("Blue platform");

        let code_region = host_blue.alloc_backing(PAGE as usize).expect("code");
        let data_region = host_blue.alloc_backing(PAGE as usize).expect("data");
        write_bytes(code_region.base, GUEST_PAYLOAD);

        let space_blue = plat_blue.new_address_space().expect("space");
        let stub_pid = plat_blue.stub_pid(space_blue).expect("stub_pid");
        map_region(&plat_blue, space_blue, CODE_VA, code_region.id, RX);
        map_region(&plat_blue, space_blue, DATA_VA, data_region.id, RW);

        let vcpu_blue = plat_blue
            .new_vcpu(&VcpuConfig {
                id: VcpuId(1),
                cpu_features: Default::default(),
            })
            .expect("vcpu");
        let mut regs = X86_64::init_user_regs(CODE_VA, DATA_VA + PAGE);
        regs.rdi = DATA_VA;
        regs.rsi = CANARY_A;
        regs.r14 = CANARY_B;
        assert_eq!(
            plat_blue.run(vcpu_blue, space_blue, &mut regs),
            Ok(Exit::Syscall)
        );

        let (export, export_fds) = plat_blue
            .export_space_live(space_blue)
            .expect("export_space_live");
        let stub_pidfd = pidfd_open(stub_pid);

        let plat_green = SeccompTrapPlatform::with_registry_and_config(
            Arc::new(BackingRegistry::new()),
            SeccompTrapConfig::default().with_handover_lifeline_ns(LIFELINE_NS),
        )
        .expect("Green platform");
        let staged = plat_green
            .import_space_live(&export, export_fds)
            .expect("import_space_live");
        plat_blue
            .commit_space_handoff(space_blue)
            .expect("commit_space_handoff");
        let space_green = staged.activate(&plat_green).expect("activate");
        drop(plat_blue);

        let vcpu_green = plat_green
            .new_vcpu(&VcpuConfig {
                id: VcpuId(1),
                cpu_features: Default::default(),
            })
            .expect("Green vcpu");
        assert_eq!(
            plat_green.run(vcpu_green, space_green, &mut regs),
            Ok(Exit::Syscall)
        );
        assert_eq!(regs.r13, CANARY_A);

        plat_green.destroy_vcpu(vcpu_green).expect("destroy_vcpu");
        plat_green
            .destroy_address_space(space_green)
            .expect("destroy_address_space");
        drop(plat_green);
        drop(host_blue);
        stub_pidfd
    };

    assert!(
        poll_in(stub_pidfd.as_raw_fd(), 2_000_000_000),
        "stub pidfd must report POLLIN after teardown"
    );
    drop(stub_pidfd);

    let after = open_fds();
    assert_eq!(
        after.len(),
        before.len(),
        "fd leak detected: before={before:?} after={after:?}"
    );
}
