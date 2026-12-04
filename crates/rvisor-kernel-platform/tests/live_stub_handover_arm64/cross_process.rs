use std::fs;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::process::Command;
use std::sync::Arc;
use std::time::Instant;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::Arch;
use rvisor_kernel_arch::arm64::Arm64;
use rvisor_kernel_core::{
    Exit, Host, HostError, Platform, PlatformError, RegionId, VcpuConfig, VcpuId,
};
use rvisor_kernel_platform::{
    BackingRegistry, ExportedRegion, LIVE_STUB_FD_COUNT, LinuxHost, LiveStubExportV1, RegionKind,
    SeccompTrapConfig, SeccompTrapPlatform,
};

use crate::helpers::*;

// ---------------------------------------------------------------------------
// Test 3: Cross-process Blue exit survival, lifeline orphan kill, digest reject
// ---------------------------------------------------------------------------

const ENV_CHILD_MODE: &str = "RVISOR_LIVE_HANDOVER_CHILD";
const ENV_CHILD_SOCK: &str = "RVISOR_LIVE_HANDOVER_SOCK_FD";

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
    write_code_payload(code_region.base);

    let space = plat.new_address_space().expect("child space");
    map_region(&plat, space, CODE_VA, code_region.id, RX);
    map_region(&plat, space, DATA_VA, data_region.id, RW);

    let vcpu = plat
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("child vcpu");

    let mut regs = Arm64::init_user_regs(CODE_VA, DATA_VA + PAGE);
    regs.pt.x[0] = DATA_VA;
    regs.pt.x[1] = CANARY_A;
    regs.pt.x[2] = 0;
    regs.pt.x[4] = CANARY_B;

    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    assert_eq!(regs.pt.x[2], 1);

    let (export, export_fds) = plat.export_space_live(space).expect("child export");
    let export_bytes = export.to_bytes();

    // Send [export_len: u32, export_bytes, pc: u64, sp: u64] + 6 stub fds + data memfd.
    let regions = host.export_regions().expect("child export_regions");
    let data_er = regions
        .into_iter()
        .find(|r| r.region_id == data_region.id)
        .expect("data exported region");

    let mut payload = Vec::with_capacity(4 + export_bytes.len() + 16);
    payload.extend_from_slice(&(export_bytes.len() as u32).to_le_bytes());
    payload.extend_from_slice(&export_bytes);
    payload.extend_from_slice(&regs.pt.pc.to_le_bytes());
    payload.extend_from_slice(&regs.pt.sp.to_le_bytes());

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
    write_code_payload(code_region.base);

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
    let mut regs = Arm64::init_user_regs(CODE_VA, DATA_VA + PAGE);
    regs.pt.x[0] = DATA_VA;
    regs.pt.x[1] = CANARY_A;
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
        .arg("cross_process::cross_process_blue_exit_survives_and_lifeline_kills_orphan")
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
fn cross_process_blue_exit_survives_and_lifeline_kills_orphan() {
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
        let pc = u64::from_le_bytes(payload[4 + export_len..12 + export_len].try_into().unwrap());
        let sp = u64::from_le_bytes(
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

        let mut regs = Arm64::init_user_regs(pc, sp);
        regs.pt.x[0] = DATA_VA;
        regs.pt.x[2] = 1;
        regs.pt.x[4] = CANARY_B;

        assert_eq!(
            plat_green.run(vcpu_green, space_green, &mut regs),
            Ok(Exit::Syscall)
        );
        assert_eq!(regs.pt.x[2], 2);
        assert_eq!(regs.pt.x[3], CANARY_A);
        assert_eq!(read_u64(data_imported.base, 8), CANARY_B);

        // USER_NOTIF slow path after Blue process exit.
        regs.pt.x[0] = NOTIF_X0;
        assert_eq!(
            plat_green.run(vcpu_green, space_green, &mut regs),
            Ok(Exit::Syscall)
        );
        assert_eq!(regs.pt.x[2], 3);
        assert_eq!(regs.pt.x[0], NOTIF_X0);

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

        let t0 = Instant::now();
        child.kill_and_wait();
        let exited = poll_in(stub_pidfd.as_raw_fd(), 2_000_000_000);
        let elapsed_ms = t0.elapsed().as_millis();
        eprintln!(
            "lifeline orphan kill observed: stub_pid={stub_pid}, lifeline_ms=50, elapsed_ms={elapsed_ms}"
        );
        assert!(
            exited,
            "orphaned stub {stub_pid} must exit via lifeline within 2s after Blue SIGKILL"
        );
    }

    // --- Sub-case C: Digest mismatch rejected cleanly, Blue rolls back and continues ---
    {
        let reg_blue = Arc::new(BackingRegistry::new());
        let host_blue = LinuxHost::with_registry(Arc::clone(&reg_blue));
        let plat_blue = SeccompTrapPlatform::with_registry_and_config(
            Arc::clone(&reg_blue),
            SeccompTrapConfig::default().with_handover_lifeline_ns(LIFELINE_NS),
        )
        .expect("Blue platform");

        let code_region = host_blue.alloc_backing(PAGE as usize).expect("code");
        let data_region = host_blue.alloc_backing(PAGE as usize).expect("data");
        write_code_payload(code_region.base);

        let space_blue = plat_blue.new_address_space().expect("space");
        map_region(&plat_blue, space_blue, CODE_VA, code_region.id, RX);
        map_region(&plat_blue, space_blue, DATA_VA, data_region.id, RW);
        let vcpu_blue = plat_blue
            .new_vcpu(&VcpuConfig {
                id: VcpuId(1),
                cpu_features: Default::default(),
            })
            .expect("vcpu");

        let mut regs = Arm64::init_user_regs(CODE_VA, DATA_VA + PAGE);
        regs.pt.x[0] = DATA_VA;
        regs.pt.x[1] = CANARY_A;
        regs.pt.x[2] = 0;
        regs.pt.x[4] = CANARY_B;
        assert_eq!(
            plat_blue.run(vcpu_blue, space_blue, &mut regs),
            Ok(Exit::Syscall)
        );

        let (export, export_fds) = plat_blue
            .export_space_live(space_blue)
            .expect("export_space_live");

        // While fenced, `destroy_address_space` and `get_fp_state` must fail closed with EBUSY.
        assert_eq!(
            plat_blue.destroy_address_space(space_blue),
            Err(PlatformError::Backend(Errno::EBUSY.raw()))
        );
        let mut fp_buf = vec![0u8; plat_blue.caps().fp_state.size as usize];
        assert_eq!(
            plat_blue.get_fp_state(vcpu_blue, &mut fp_buf),
            Err(PlatformError::Backend(Errno::EBUSY.raw()))
        );

        let plat_green = SeccompTrapPlatform::with_registry_and_config(
            Arc::new(BackingRegistry::new()),
            SeccompTrapConfig::default().with_handover_lifeline_ns(LIFELINE_NS),
        )
        .expect("Green platform");

        // Empty `slots`, `spawn_seq == 0`, and digest mismatch must all be rejected cleanly
        // even when 6 valid descriptors are supplied (so the M5 checks, not `fds.len() != 6`, run).
        let dup_six = |src: &[OwnedFd]| -> Vec<OwnedFd> {
            src.iter().map(|fd| dup_cloexec(fd.as_raw_fd())).collect()
        };
        let mut bad_empty_slots = export.clone();
        bad_empty_slots.slots.clear();
        assert_eq!(
            plat_green
                .import_space_live(&bad_empty_slots, dup_six(&export_fds))
                .err(),
            Some(PlatformError::InvalidArgument)
        );
        let mut bad_spawn_seq = export.clone();
        bad_spawn_seq.spawn_seq = 0;
        assert_eq!(
            plat_green
                .import_space_live(&bad_spawn_seq, dup_six(&export_fds))
                .err(),
            Some(PlatformError::InvalidArgument)
        );
        let mut bad_digest = export;
        bad_digest.stub_abi_digest[0] ^= 0xFF;
        assert!(matches!(
            plat_green.import_space_live(&bad_digest, export_fds),
            Err(PlatformError::InvalidArgument)
        ));

        // Verify `BackingRegistry::import_device` rejects a non-char-device regular file,
        // and `LinuxHost::import_region` rejects a writable fd for `RegionKind::PrivateFile`.
        struct ScopedTempDir(std::path::PathBuf);
        impl Drop for ScopedTempDir {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let tmp_dir = ScopedTempDir(std::env::temp_dir().join(format!(
            "rvisor-handover-import-checks-{}-{}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        )));
        fs::create_dir_all(&tmp_dir.0).expect("create temp dir");
        let reg_path = tmp_dir.0.join("rw.bin");
        let rw_file = fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&reg_path)
            .expect("open rw file");
        rw_file.set_len(PAGE).expect("set_len");
        let reg_check = Arc::new(BackingRegistry::new());
        assert_eq!(
            reg_check
                .import_device(1, dup_cloexec(rw_file.as_raw_fd()))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidInput
        );
        let host_check = LinuxHost::with_registry(Arc::clone(&reg_check));
        assert_eq!(
            host_check.import_region(ExportedRegion {
                region_id: RegionId(999),
                kind: RegionKind::PrivateFile,
                fd_offset: 0,
                len: PAGE,
                source_id: None,
                fd: rw_file.into(),
            }),
            Err(HostError::InvalidArgument)
        );

        plat_blue
            .abort_space_handoff(space_blue)
            .expect("abort_space_handoff");
        assert_eq!(
            plat_blue.run(vcpu_blue, space_blue, &mut regs),
            Ok(Exit::Syscall)
        );
        assert_eq!(regs.pt.x[2], 2);
        assert_eq!(regs.pt.x[3], CANARY_A);
        assert_eq!(read_u64(data_region.base, 8), CANARY_B);

        plat_blue.destroy_vcpu(vcpu_blue).expect("destroy_vcpu");
        plat_blue
            .destroy_address_space(space_blue)
            .expect("destroy_address_space");
    }
}

// ---------------------------------------------------------------------------
// Test 4: Zero fd or process leaks after handover + teardown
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

    let (stub_pidfd, slot_pidfd) = {
        let reg_blue = Arc::new(BackingRegistry::new());
        let host_blue = LinuxHost::with_registry(Arc::clone(&reg_blue));
        let plat_blue = SeccompTrapPlatform::with_registry_and_config(
            Arc::clone(&reg_blue),
            SeccompTrapConfig::default().with_handover_lifeline_ns(LIFELINE_NS),
        )
        .expect("Blue platform");

        let code_region = host_blue.alloc_backing(PAGE as usize).expect("code");
        let data_region = host_blue.alloc_backing(PAGE as usize).expect("data");
        write_code_payload(code_region.base);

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
        let mut regs = Arm64::init_user_regs(CODE_VA, DATA_VA + PAGE);
        regs.pt.x[0] = DATA_VA;
        regs.pt.x[1] = CANARY_A;
        regs.pt.x[4] = CANARY_B;
        assert_eq!(
            plat_blue.run(vcpu_blue, space_blue, &mut regs),
            Ok(Exit::Syscall)
        );

        let (export, export_fds) = plat_blue
            .export_space_live(space_blue)
            .expect("export_space_live");
        let stub_pidfd = pidfd_open(stub_pid);
        let slot_pidfd = pidfd_open(export.slots[0].tid);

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
        assert_eq!(regs.pt.x[3], CANARY_A);

        plat_green.destroy_vcpu(vcpu_green).expect("destroy_vcpu");
        plat_green
            .destroy_address_space(space_green)
            .expect("destroy_address_space");
        drop(plat_green);
        drop(host_blue);
        (stub_pidfd, slot_pidfd)
    };

    // Both stub and slot vCPU processes must have exited promptly.
    assert!(
        poll_in(stub_pidfd.as_raw_fd(), 2_000_000_000),
        "stub pidfd must report POLLIN after teardown"
    );
    assert!(
        poll_in(slot_pidfd.as_raw_fd(), 2_000_000_000),
        "slot vCPU pidfd must report POLLIN after teardown"
    );
    drop(stub_pidfd);
    drop(slot_pidfd);

    let after = open_fds();
    assert_eq!(
        after.len(),
        before.len(),
        "fd leak detected: before={before:?} after={after:?}"
    );
}
