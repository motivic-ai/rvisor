use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Barrier};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::Arch;
use rvisor_kernel_arch::x86_64::X86_64;
use rvisor_kernel_core::{Exit, Host, HostError, Platform, VcpuConfig, VcpuId};
use rvisor_kernel_platform::{
    BackingRegistry, ExportedRegion, LIVE_STUB_ARCH_X86_64, LIVE_STUB_FD_COUNT, LinuxHost,
    LiveStubExportV1, SeccompTrapConfig, SeccompTrapPlatform,
};

use crate::helpers::*;

// ---------------------------------------------------------------------------
// Test 1A: In-process live handover (SharedMemfd + LinuxHost + XMM continuity)
// ---------------------------------------------------------------------------

#[test]
fn in_process_live_handover_shared_mem_and_xmm_continuity() {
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
    write_bytes(code_region.base, GUEST_PAYLOAD);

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

    let mut regs = X86_64::init_user_regs(CODE_VA, DATA_VA + PAGE);
    regs.rdi = DATA_VA;
    regs.rsi = CANARY_A;
    regs.r12 = 0;
    regs.r14 = CANARY_B;

    // Trap 1 on Blue: guest writes CANARY_A to [DATA_VA], loads CANARY_A into xmm0, r12 = 1.
    assert_eq!(
        plat_blue.run(vcpu_blue, space_blue, &mut regs),
        Ok(Exit::Syscall)
    );
    assert_eq!(regs.r12, 1);
    assert_eq!(regs.orig_rax, 39);
    assert_eq!(read_u64(data_region.base, 0), CANARY_A);
    let data_map_before = proc_maps_entry(stub_pid, DATA_VA).expect("data mapping before handover");

    // Capture live FP/XMM state on Blue before export (warden-level FP transfer).
    let mut fp_buf = vec![0u8; plat_blue.caps().fp_state.size as usize];
    plat_blue
        .get_fp_state(vcpu_blue, &mut fp_buf)
        .expect("get_fp_state on Blue");

    // Export space and regions from Blue and send over UnixStream::pair (SCM_RIGHTS).
    let (export, export_fds) = plat_blue
        .export_space_live(space_blue)
        .expect("export_space_live");
    assert_eq!(export_fds.len(), LIVE_STUB_FD_COUNT);
    assert_eq!(export.arch, LIVE_STUB_ARCH_X86_64);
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

    // Resume on Green: restore FP/XMM state and run Trap 2.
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
        Ok(Exit::Syscall),
        "zero spurious exits across Blue -> Green handover"
    );
    assert_eq!(regs.r12, 2, "syscall sequence must be continuous");
    assert_eq!(regs.r13, CANARY_A, "guest must read CANARY_A intact");
    assert_eq!(
        regs.r15, CANARY_A,
        "guest must observe preserved XMM0 state across handover"
    );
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

    // Trap 3 on Green.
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
// Test 1B: In-process live handover with MapSource::Device VMA continuity
// ---------------------------------------------------------------------------

#[cfg(feature = "test-device")]
#[test]
fn in_process_live_handover_device_mmio_continuity() {
    use std::fs;
    use std::os::unix::fs::FileExt;

    use rvisor_kernel_core::{CacheMode, DeviceRange, GuestRange, MapSource};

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
    write_bytes(code_region.base, GUEST_PAYLOAD);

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

    let mut regs = X86_64::init_user_regs(CODE_VA, DEV_VA + PAGE);
    regs.rdi = DEV_VA;
    regs.rsi = CANARY_A;
    regs.r12 = 0;
    regs.r14 = CANARY_B;

    assert_eq!(
        plat_blue.run(vcpu_blue, space_blue, &mut regs),
        Ok(Exit::Syscall)
    );
    assert_eq!(regs.r12, 1);
    let dev_map_before = proc_maps_entry(stub_pid, DEV_VA).expect("device VMA before handover");
    assert_eq!(dev_map_before.0, DEV_VA);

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
    assert_eq!(regs.r12, 2);
    assert_eq!(regs.r13, CANARY_A);

    let dev_file = fs::File::from(dev_fd_check);
    let mut word = [0u8; 8];
    dev_file
        .read_exact_at(&mut word, DEV_VA + 8)
        .expect("read device memfd");
    assert_eq!(u64::from_le_bytes(word), CANARY_B);

    let dev_map_after = proc_maps_entry(stub_pid, DEV_VA).expect("device VMA after handover");
    assert_eq!(dev_map_after, dev_map_before);

    plat_green.destroy_vcpu(vcpu_green).expect("destroy_vcpu");
    plat_green
        .destroy_address_space(space_green)
        .expect("destroy_address_space");
}

// ---------------------------------------------------------------------------
// Test 2: Multi-vCPU concurrent live handover preserving all slots
// ---------------------------------------------------------------------------

#[test]
fn multi_vcpu_live_handover_preserves_all_slots_and_runs_concurrently() {
    let _guard = fd_shared();
    const NUM_VCPUS: usize = 4;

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
    map_region(&plat_blue, space_blue, CODE_VA, code_region.id, RX);
    map_region(&plat_blue, space_blue, DATA_VA, data_region.id, RW);

    let vcpus_blue: Vec<VcpuId> = (0..NUM_VCPUS)
        .map(|i| {
            plat_blue
                .new_vcpu(&VcpuConfig {
                    id: VcpuId((i + 1) as u32),
                    cpu_features: Default::default(),
                })
                .expect("new_vcpu")
        })
        .collect();

    let mut all_regs: Vec<_> = (0..NUM_VCPUS)
        .map(|i| {
            let slot_va = DATA_VA + (i as u64) * 64;
            let mut r = X86_64::init_user_regs(CODE_VA, DATA_VA + PAGE);
            r.rdi = slot_va;
            r.rsi = CANARY_A + i as u64;
            r.r12 = 0;
            r.r14 = CANARY_B + i as u64;
            r
        })
        .collect();

    // Run all 4 vCPUs concurrently on Blue to populate multiple vCPU thread slots.
    let barrier = Barrier::new(NUM_VCPUS);
    std::thread::scope(|s| {
        for (idx, (&vcpu, regs)) in vcpus_blue.iter().zip(all_regs.iter_mut()).enumerate() {
            let plat = &plat_blue;
            let b = &barrier;
            s.spawn(move || {
                b.wait();
                assert_eq!(plat.run(vcpu, space_blue, regs), Ok(Exit::Syscall));
                assert_eq!(regs.r12, 1);
                assert_eq!(read_u64(data_region.base, idx * 64), CANARY_A + idx as u64);
            });
        }
    });

    let threads_before = plat_blue.debug_vcpu_threads(space_blue);
    assert!(!threads_before.is_empty());

    let (export, export_fds) = plat_blue
        .export_space_live(space_blue)
        .expect("export_space_live");
    assert_eq!(export.slots.len(), threads_before.len());

    let reg_green = Arc::new(BackingRegistry::new());
    let host_green = LinuxHost::with_registry(Arc::clone(&reg_green));
    let mut green_data_base = 0usize;
    for er in host_blue.export_regions().expect("export_regions") {
        let rid = er.region_id;
        let imported = host_green.import_region(er).expect("import_region");
        if rid == data_region.id {
            green_data_base = imported.base;
        }
    }

    let plat_green = SeccompTrapPlatform::with_registry_and_config(
        Arc::clone(&reg_green),
        SeccompTrapConfig::default().with_handover_lifeline_ns(LIFELINE_NS),
    )
    .expect("Green platform");

    let staged = plat_green
        .import_space_live(&export, export_fds)
        .expect("import_space_live");
    plat_blue
        .commit_space_handoff(space_blue)
        .expect("commit_space_handoff");
    let space_green = staged.activate(&plat_green).expect("activate_live_space");
    drop(plat_blue);
    drop(host_blue);

    assert_eq!(
        plat_green.debug_vcpu_threads(space_green),
        threads_before,
        "all vCPU thread slots must be preserved across handover"
    );

    let vcpus_green: Vec<VcpuId> = (0..NUM_VCPUS)
        .map(|i| {
            plat_green
                .new_vcpu(&VcpuConfig {
                    id: VcpuId((i + 1) as u32),
                    cpu_features: Default::default(),
                })
                .expect("Green vcpu")
        })
        .collect();

    let barrier2 = Barrier::new(NUM_VCPUS);
    std::thread::scope(|s| {
        for (idx, (&vcpu, regs)) in vcpus_green.iter().zip(all_regs.iter_mut()).enumerate() {
            let plat = &plat_green;
            let b = &barrier2;
            s.spawn(move || {
                b.wait();
                assert_eq!(plat.run(vcpu, space_green, regs), Ok(Exit::Syscall));
                assert_eq!(regs.r12, 2);
                assert_eq!(regs.r13, CANARY_A + idx as u64);
                assert_eq!(
                    read_u64(green_data_base, idx * 64 + 8),
                    CANARY_B + idx as u64
                );
            });
        }
    });

    for v in vcpus_green {
        plat_green.destroy_vcpu(v).expect("destroy_vcpu");
    }
    plat_green
        .destroy_address_space(space_green)
        .expect("destroy_address_space");
}

// ---------------------------------------------------------------------------
// Test 4: Usertrap syscall-site patching across abort and commit
// ---------------------------------------------------------------------------

#[test]
fn usertrap_syscall_patching_survives_abort_and_repatches_on_green() {
    let _guard = fd_shared();

    let cfg = SeccompTrapConfig::default()
        .with_patch_threshold(1)
        .with_handover_lifeline_ns(LIFELINE_NS);

    let reg_blue = Arc::new(BackingRegistry::new());
    let host_blue = LinuxHost::with_registry(Arc::clone(&reg_blue));
    let plat_blue =
        SeccompTrapPlatform::with_registry_and_config(Arc::clone(&reg_blue), cfg).expect("Blue");

    let code_region = host_blue.alloc_backing(PAGE as usize).expect("code");
    let data_region = host_blue.alloc_backing(PAGE as usize).expect("data");
    write_bytes(code_region.base, LOOP_SYSCALL_PAYLOAD);

    let space_blue = plat_blue.new_address_space().expect("space");
    map_region(&plat_blue, space_blue, CODE_VA, code_region.id, RX);
    map_region(&plat_blue, space_blue, DATA_VA, data_region.id, RW);

    let has_fsgsbase = plat_blue
        .debug_stub_layout(space_blue)
        .expect("layout")
        .has_fsgsbase;

    let vcpu_blue = plat_blue
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("vcpu");
    let mut regs = X86_64::init_user_regs(CODE_VA, DATA_VA + PAGE);
    regs.r12 = 0;

    // Trap 1 on Blue: SIGSYS -> patches site (if host has FSGSBASE).
    assert_eq!(
        plat_blue.run(vcpu_blue, space_blue, &mut regs),
        Ok(Exit::Syscall)
    );
    assert_eq!(regs.r12, 1);
    assert_eq!(regs.orig_rax, 39);
    // Trap 2 on Blue: hits patched trampoline!
    assert_eq!(
        plat_blue.run(vcpu_blue, space_blue, &mut regs),
        Ok(Exit::Syscall)
    );
    assert_eq!(regs.r12, 2);
    assert_eq!(regs.orig_rax, 39);
    if has_fsgsbase {
        let st = plat_blue.debug_usertrap_stats(space_blue).expect("stats");
        assert_eq!(st.patched_sites, 1, "site must be patched on Blue");
        assert!(st.patched_exits >= 1, "patched trampoline must run on Blue");
    }

    // Export unpatches the site cleanly; abort lets Blue continue & re-patch!
    let (_exp1, fds1) = plat_blue
        .export_space_live(space_blue)
        .expect("export 1 on Blue");
    drop(fds1);
    if has_fsgsbase {
        let st = plat_blue.debug_usertrap_stats(space_blue).expect("stats");
        assert_eq!(
            st.patched_sites, 0,
            "export must restore original bytes and clear patched sites"
        );
    }

    plat_blue
        .abort_space_handoff(space_blue)
        .expect("abort on Blue");

    // Trap 3 & 4 on Blue after abort: re-patches and hits patched trampoline again.
    assert_eq!(
        plat_blue.run(vcpu_blue, space_blue, &mut regs),
        Ok(Exit::Syscall)
    );
    assert_eq!(regs.r12, 3);
    assert_eq!(
        plat_blue.run(vcpu_blue, space_blue, &mut regs),
        Ok(Exit::Syscall)
    );
    assert_eq!(regs.r12, 4);
    if has_fsgsbase {
        let st = plat_blue.debug_usertrap_stats(space_blue).expect("stats");
        assert_eq!(
            st.patched_sites, 1,
            "site must re-patch on Blue after abort"
        );
        assert!(
            st.patched_exits >= 2,
            "patched trampoline must execute again on Blue after abort"
        );
    }

    // Export -> commit -> import regions & space on Green -> activate -> re-patch on Green!
    let (export, export_fds) = plat_blue
        .export_space_live(space_blue)
        .expect("export 2 on Blue");
    let exported_regions = host_blue.export_regions().expect("export_regions");

    let reg_green = Arc::new(BackingRegistry::new());
    let host_green = LinuxHost::with_registry(Arc::clone(&reg_green));
    for er in exported_regions {
        host_green.import_region(er).expect("import_region");
    }

    let plat_green =
        SeccompTrapPlatform::with_registry_and_config(Arc::clone(&reg_green), cfg).expect("Green");
    let staged = plat_green
        .import_space_live(&export, export_fds)
        .expect("import_space_live");
    plat_blue
        .commit_space_handoff(space_blue)
        .expect("commit_space_handoff");
    let space_green = staged.activate(&plat_green).expect("activate_live_space");
    drop(plat_blue);
    drop(host_blue);

    let vcpu_green = plat_green
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .expect("Green vcpu");

    // Trap 5 on Green: SIGSYS -> re-patches site using exported `ut_maps`!
    assert_eq!(
        plat_green.run(vcpu_green, space_green, &mut regs),
        Ok(Exit::Syscall)
    );
    assert_eq!(regs.r12, 5);
    assert_eq!(regs.orig_rax, 39);
    // Trap 6 on Green: hits Green's freshly patched trampoline!
    assert_eq!(
        plat_green.run(vcpu_green, space_green, &mut regs),
        Ok(Exit::Syscall)
    );
    assert_eq!(regs.r12, 6);
    assert_eq!(regs.orig_rax, 39);

    if has_fsgsbase {
        let st = plat_green.debug_usertrap_stats(space_green).expect("stats");
        assert_eq!(st.patched_sites, 1, "site must be patched on Green");
        assert!(
            st.patched_exits >= 1,
            "patched trampoline must execute on Green"
        );
    }

    plat_green.destroy_vcpu(vcpu_green).expect("destroy_vcpu");
    plat_green
        .destroy_address_space(space_green)
        .expect("destroy_address_space");
}
