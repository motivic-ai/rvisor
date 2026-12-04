use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::Arc;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::Arch;
use rvisor_kernel_arch::arm64::Arm64;
use rvisor_kernel_core::{
    Exit, ExtentRun, GuestRange, Host, HostError, MapSource, Platform, PlatformError, Prot,
    VcpuConfig, VcpuId,
};
use rvisor_kernel_platform::{
    BackingRegistry, ExportedRegion, LIVE_STUB_FD_COUNT, LinuxHost, LiveStubExportV1,
    SeccompTrapConfig, SeccompTrapPlatform,
};

use crate::helpers::*;

// ---------------------------------------------------------------------------
// Test 1A: In-process live handover (SharedMemfd + LinuxHost + USER_NOTIF)
// ---------------------------------------------------------------------------

#[test]
fn in_process_live_handover_shared_mem_and_notif_continuity() {
    let _guard = fd_shared();

    let reg_blue = Arc::new(BackingRegistry::new());
    let host_blue = LinuxHost::with_registry(Arc::clone(&reg_blue));
    let plat_blue = SeccompTrapPlatform::with_registry_and_config(
        Arc::clone(&reg_blue),
        SeccompTrapConfig::default().with_handover_lifeline_ns(LIFELINE_NS),
    )
    .expect("create Blue platform");

    let code_region = host_blue
        .alloc_backing(PAGE as usize)
        .expect("code backing");
    let data_region = host_blue
        .alloc_backing(PAGE as usize)
        .expect("data backing");
    write_code_payload(code_region.base);

    let space_blue = plat_blue.new_address_space().expect("new_address_space");
    let stub_pid = plat_blue.stub_pid(space_blue).expect("stub_pid");
    map_region(&plat_blue, space_blue, CODE_VA, code_region.id, RX);
    map_region(&plat_blue, space_blue, DATA_VA, data_region.id, RW);

    let vcpu_blue = plat_blue
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu");

    let mut regs = Arm64::init_user_regs(CODE_VA, DATA_VA + PAGE);
    regs.pt.x[0] = DATA_VA;
    regs.pt.x[1] = CANARY_A;
    regs.pt.x[2] = 0;
    regs.pt.x[4] = CANARY_B;

    // Trap 1 on Blue: guest writes CANARY_A to [DATA_VA], x2 becomes 1.
    assert_eq!(
        plat_blue.run(vcpu_blue, space_blue, &mut regs),
        Ok(Exit::Syscall)
    );
    assert_eq!(regs.pt.x[2], 1);
    assert_eq!(read_u64(data_region.base, 0), CANARY_A);
    let data_map_before = proc_maps_entry(stub_pid, DATA_VA).expect("data mapping before handover");

    // Export space and regions from Blue and send over UnixStream::pair (SCM_RIGHTS).
    let (export, export_fds) = plat_blue
        .export_space_live(space_blue)
        .expect("export_space_live");
    assert_eq!(export_fds.len(), LIVE_STUB_FD_COUNT);
    let export_bytes = export.to_bytes();

    let exported_regions = host_blue.export_regions().expect("export_regions");
    assert_eq!(exported_regions.len(), 2);

    let (tx, rx) = UnixStream::pair().expect("UnixStream::pair");
    let raw_fds: Vec<RawFd> = export_fds.iter().map(AsRawFd::as_raw_fd).collect();
    send_msg_with_fds(&tx, &export_bytes, &raw_fds);
    drop(export_fds);

    let (recv_bytes, recv_fds) = recv_msg_with_fds(&rx, LIVE_STUB_FD_COUNT);
    let decoded = LiveStubExportV1::from_bytes(&recv_bytes).expect("from_bytes");
    assert_eq!(decoded, export);

    // Import regions into Green's isolated BackingRegistry + LinuxHost under exact RegionIds.
    let reg_green = Arc::new(BackingRegistry::new());
    let host_green = LinuxHost::with_registry(Arc::clone(&reg_green));
    let mut green_data_base = 0usize;
    for er in exported_regions {
        let rid = er.region_id;
        let kind = er.kind;
        let len = er.len;
        let dup_for_collision = dup_cloexec(er.fd.as_raw_fd());
        let imported = host_green.import_region(er).expect("import_region");
        assert_eq!(imported.id, rid);
        if rid == data_region.id {
            green_data_base = imported.base;
        }
        // Collision on same RegionId must fail closed with EEXIST.
        let dup_err = host_green.import_region(ExportedRegion {
            region_id: rid,
            kind,
            fd_offset: 0,
            len,
            source_id: None,
            fd: dup_for_collision,
        });
        assert_eq!(dup_err, Err(HostError::Io(Errno::EEXIST.raw())));
    }
    assert_ne!(green_data_base, 0);
    // Fresh allocation on Green must never collide with imported RegionIds.
    let fresh_green = host_green
        .alloc_backing(PAGE as usize)
        .expect("fresh alloc");
    assert!(fresh_green.id.0 > data_region.id.0.max(code_region.id.0));
    host_green
        .release_region(fresh_green.id)
        .expect("release fresh");

    // Stage on Green -> Commit on Blue -> Activate on Green -> Drop Blue!
    let plat_green = SeccompTrapPlatform::with_registry_and_config(
        Arc::clone(&reg_green),
        SeccompTrapConfig::default().with_handover_lifeline_ns(LIFELINE_NS),
    )
    .expect("create Green platform");

    let staged = plat_green
        .import_space_live(&decoded, recv_fds)
        .expect("import_space_live");
    assert_eq!(staged.stub_pid(), stub_pid);

    plat_blue
        .commit_space_handoff(space_blue)
        .expect("commit_space_handoff");
    let space_green = staged.activate(&plat_green).expect("activate_live_space");

    // Dropping Blue completely must NOT kill the live stub!
    drop(plat_blue);
    drop(host_blue);

    // Resume on Green: Trap 2 reads CANARY_A into x3 and writes CANARY_B to [DATA_VA + 8].
    let vcpu_green = plat_green
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu on Green");

    assert_eq!(
        plat_green.run(vcpu_green, space_green, &mut regs),
        Ok(Exit::Syscall),
        "zero spurious exits across Blue -> Green handover"
    );
    assert_eq!(regs.pt.x[2], 2, "syscall sequence must be continuous");
    assert_eq!(regs.pt.x[3], CANARY_A, "guest must read CANARY_A intact");
    assert_eq!(
        read_u64(green_data_base, 8),
        CANARY_B,
        "Green's shared mapping must observe CANARY_B written by guest"
    );

    let data_map_after = proc_maps_entry(stub_pid, DATA_VA).expect("data mapping after handover");
    assert_eq!(
        data_map_after, data_map_before,
        "stub data VMA inode & offset must be unchanged across handover"
    );

    // Trap 3 on Green: trigger USER_NOTIF slow path (`x0 = 0x0000_7EFD_FFFF_FDFC`).
    regs.pt.x[0] = NOTIF_X0;
    assert_eq!(
        plat_green.run(vcpu_green, space_green, &mut regs),
        Ok(Exit::Syscall)
    );
    assert_eq!(regs.pt.x[2], 3);
    assert_eq!(
        regs.pt.x[0], NOTIF_X0,
        "USER_NOTIF slow path must recover exact 64-bit x0 on Green"
    );
    assert_eq!(regs.orig_x0, NOTIF_X0);

    plat_green.destroy_vcpu(vcpu_green).expect("destroy_vcpu");
    plat_green
        .destroy_address_space(space_green)
        .expect("destroy_address_space");
}

// ---------------------------------------------------------------------------
// Test 1B: In-process live handover with MapSource::Device VMA continuity
// ---------------------------------------------------------------------------

#[cfg(feature = "test-device")]
#[test]
fn in_process_live_handover_device_and_notif_continuity() {
    use rvisor_kernel_core::{CacheMode, DeviceRange};

    let _guard = fd_shared();

    let reg_blue = Arc::new(BackingRegistry::new());
    let host_blue = LinuxHost::with_registry(Arc::clone(&reg_blue));
    let plat_blue = SeccompTrapPlatform::with_registry_and_config(
        Arc::clone(&reg_blue),
        SeccompTrapConfig::default().with_handover_lifeline_ns(LIFELINE_NS),
    )
    .expect("create Blue platform");

    let code_region = host_blue
        .alloc_backing(PAGE as usize)
        .expect("code backing");
    write_code_payload(code_region.base);

    // Register a memfd stand-in device sized to hold offset DEV_VA + PAGE.
    let dev_fd = create_memfd_sized(c"rvisor-handover-dev", DEV_VA + PAGE);
    let dev_fd_check = dup_cloexec(dev_fd.as_raw_fd());
    let device_id = reg_blue.register_device_for_test(dev_fd);

    let space_blue = plat_blue.new_address_space().expect("new_address_space");
    let stub_pid = plat_blue.stub_pid(space_blue).expect("stub_pid");
    map_region(&plat_blue, space_blue, CODE_VA, code_region.id, RX);
    plat_blue
        .map(
            space_blue,
            GuestRange::new(DEV_VA, PAGE),
            MapSource::Device(DeviceRange {
                device_id,
                offset: DEV_VA,
                len: PAGE,
                cache_mode: CacheMode::WriteBack,
            }),
            RW,
        )
        .expect("map MapSource::Device");

    let vcpu_blue = plat_blue
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu");

    let mut regs = Arm64::init_user_regs(CODE_VA, DEV_VA + PAGE);
    regs.pt.x[0] = DEV_VA;
    regs.pt.x[1] = CANARY_A;
    regs.pt.x[2] = 0;
    regs.pt.x[4] = CANARY_B;

    // Trap 1 on Blue: writes CANARY_A into the live device VMA.
    assert_eq!(
        plat_blue.run(vcpu_blue, space_blue, &mut regs),
        Ok(Exit::Syscall)
    );
    assert_eq!(regs.pt.x[2], 1);
    let dev_map_before = proc_maps_entry(stub_pid, DEV_VA).expect("device VMA before handover");
    assert_eq!(
        dev_map_before.0, DEV_VA,
        "device VMA offset must equal DEV_VA"
    );

    // Export space + device descriptors from Blue.
    let (export, export_fds) = plat_blue
        .export_space_live(space_blue)
        .expect("export_space_live");
    let exported_devices = reg_blue.export_devices().expect("export_devices");
    assert_eq!(exported_devices.len(), 1);
    assert_eq!(exported_devices[0].0, device_id);

    let (tx, rx) = UnixStream::pair().expect("UnixStream::pair");
    let mut all_fds: Vec<RawFd> = export_fds.iter().map(AsRawFd::as_raw_fd).collect();
    all_fds.push(exported_devices[0].1.as_raw_fd());
    send_msg_with_fds(&tx, &export.to_bytes(), &all_fds);
    drop(export_fds);
    drop(exported_devices);

    let (recv_bytes, mut recv_fds) = recv_msg_with_fds(&rx, LIVE_STUB_FD_COUNT + 1);
    let dev_fd_green = recv_fds.pop().unwrap();
    let decoded = LiveStubExportV1::from_bytes(&recv_bytes).expect("from_bytes");

    // Import device into Green's BackingRegistry under exact device_id + test fail-closed cases.
    let reg_green = Arc::new(BackingRegistry::new());
    let dup_non_char = dup_cloexec(dev_fd_green.as_raw_fd());
    assert_eq!(
        reg_green
            .import_device(device_id, dup_non_char)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::InvalidInput
    );
    let dup_dev = dup_cloexec(dev_fd_green.as_raw_fd());
    let dup_zero = dup_cloexec(dev_fd_green.as_raw_fd());
    assert_eq!(
        reg_green
            .import_device_for_test(0, dup_zero)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::InvalidInput
    );
    reg_green
        .import_device_for_test(device_id, dev_fd_green)
        .expect("import_device_for_test");
    assert_eq!(
        reg_green
            .import_device_for_test(device_id, dup_dev)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::AlreadyExists
    );
    // Next fresh device registration must not collide with imported device_id.
    let fresh_dev = create_memfd_sized(c"rvisor-fresh-dev", PAGE);
    let fresh_dev_id = reg_green.register_device_for_test(fresh_dev);
    assert!(fresh_dev_id > device_id);

    let plat_green = SeccompTrapPlatform::with_registry_and_config(
        Arc::clone(&reg_green),
        SeccompTrapConfig::default().with_handover_lifeline_ns(LIFELINE_NS),
    )
    .expect("create Green platform");

    let staged = plat_green
        .import_space_live(&decoded, recv_fds)
        .expect("import_space_live");
    plat_blue
        .commit_space_handoff(space_blue)
        .expect("commit_space_handoff");
    let space_green = staged.activate(&plat_green).expect("activate_live_space");
    drop(plat_blue);
    drop(host_blue);

    // Resume on Green: guest reads CANARY_A and writes CANARY_B through the surviving device VMA.
    let vcpu_green = plat_green
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu on Green");

    assert_eq!(
        plat_green.run(vcpu_green, space_green, &mut regs),
        Ok(Exit::Syscall)
    );
    assert_eq!(regs.pt.x[2], 2);
    assert_eq!(regs.pt.x[3], CANARY_A);

    // Verify CANARY_B landed at offset DEV_VA + 8 in the underlying device memfd.
    use std::os::unix::fs::FileExt;
    let dev_file = std::fs::File::from(dev_fd_check);
    let mut word = [0u8; 8];
    dev_file
        .read_exact_at(&mut word, DEV_VA + 8)
        .expect("read device memfd");
    assert_eq!(u64::from_le_bytes(word), CANARY_B);

    let dev_map_after = proc_maps_entry(stub_pid, DEV_VA).expect("device VMA after handover");
    assert_eq!(
        dev_map_after, dev_map_before,
        "live MapSource::Device VMA must keep exact inode & offset across handover"
    );

    // Verify USER_NOTIF slow path on Green.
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

// ---------------------------------------------------------------------------
// Test 2: Pre-Commit abort rolls back cleanly on Blue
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

    let code_region = host_blue
        .alloc_backing(PAGE as usize)
        .expect("code backing");
    let data_region = host_blue
        .alloc_backing(PAGE as usize)
        .expect("data backing");
    write_code_payload(code_region.base);

    let space_blue = plat_blue.new_address_space().expect("new_address_space");
    map_region(&plat_blue, space_blue, CODE_VA, code_region.id, RX);
    map_region(&plat_blue, space_blue, DATA_VA, data_region.id, RW);

    let vcpu_blue = plat_blue
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("new_vcpu");

    let mut regs = Arm64::init_user_regs(CODE_VA, DATA_VA + PAGE);
    regs.pt.x[0] = DATA_VA;
    regs.pt.x[1] = CANARY_A;
    regs.pt.x[2] = 0;
    regs.pt.x[4] = CANARY_B;

    assert_eq!(
        plat_blue.run(vcpu_blue, space_blue, &mut regs),
        Ok(Exit::Syscall)
    );
    assert_eq!(regs.pt.x[2], 1);
    assert_eq!(read_u64(data_region.base, 0), CANARY_A);

    // Export on Blue -> space is now fenced.
    let (export, export_fds) = plat_blue
        .export_space_live(space_blue)
        .expect("export_space_live");

    // Verify fence rejects map/protect/unmap/run with EBUSY.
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

    // Stage on Green, then drop StagedLiveSpace WITHOUT activating.
    let reg_green = Arc::new(BackingRegistry::new());
    let plat_green = SeccompTrapPlatform::with_registry_and_config(
        reg_green,
        SeccompTrapConfig::default().with_handover_lifeline_ns(LIFELINE_NS),
    )
    .expect("create Green platform");
    let staged = plat_green
        .import_space_live(&export, export_fds)
        .expect("import_space_live");
    drop(staged);
    drop(plat_green);

    // Roll back on Blue and resume cleanly.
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

    // USER_NOTIF must still work on Blue after rollback!
    regs.pt.x[0] = NOTIF_X0;
    assert_eq!(
        plat_blue.run(vcpu_blue, space_blue, &mut regs),
        Ok(Exit::Syscall)
    );
    assert_eq!(regs.pt.x[2], 3);
    assert_eq!(regs.pt.x[0], NOTIF_X0);

    plat_blue.destroy_vcpu(vcpu_blue).expect("destroy_vcpu");
    plat_blue
        .destroy_address_space(space_blue)
        .expect("destroy_address_space");
}
