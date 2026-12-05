use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use rvisor_protocol::{
    FrameHeader, HostArch, HostProbe, JobId, JoinRequest, PROTOCOL_VERSION, PreemptionOutcome,
    WorkerMessage,
};
use rvisor_warden_gpu::inventory::{host_gpu_inventory, parse_gpu_uuid};
use rvisor_warden_gpu::nvidia::PciLocation;
use rvisor_warden_gpu::sandbox::{GpuFlags, SandboxDevices};
use rvisor_warden_gpu::scrub::{
    DirtyReason, GpuLeaseState, GpuSlotKey, MockGpuHealthChecker, MockGpuScrubber,
};
use rvisor_worker::{
    ExposureConfig, ExposureTracker, GpuBrokerCleaner, GpuBrokerConfig, GpuBrokerManager,
    GpuCleanupHook, GpuCleanupReason, GpuCleanupReport, GpuScrubAdapter, PersistedGpuScrubAdapter,
    format_nvidia_gpu_spec, join_request_frame_version, probe_gpu_classes_from_root,
};

use crate::harness::{
    BrokerCleanupGuard, MockCgroupFactory, TempDir, non_root_uid_gid, setup_synthetic_nvidia_sysfs,
    write_executable_script,
};

#[test]
fn probe_gpu_classes_and_join_request_framing_v1_vs_v4() {
    let empty_dir = TempDir::new("gpu11-empty-sysfs");
    let empty_classes = probe_gpu_classes_from_root(empty_dir.path());
    assert!(
        empty_classes.is_empty(),
        "non-GPU host root must produce empty gpu_classes"
    );

    let gpu_dir = TempDir::new("gpu11-nvidia-sysfs");
    setup_synthetic_nvidia_sysfs(gpu_dir.path());
    let classes = probe_gpu_classes_from_root(gpu_dir.path());
    assert_eq!(classes.len(), 2, "expected 1 whole GPU + 1 MIG slice");
    assert!(
        classes
            .iter()
            .any(|c| c.class.pci_device_id == 0x2330 && c.class.mig_profile.is_empty()),
        "expected whole H100 class: {classes:?}"
    );
    assert!(
        classes
            .iter()
            .any(|c| c.class.pci_device_id == 0x20b2 && !c.class.mig_profile.is_empty()),
        "expected MIG A100 class: {classes:?}"
    );

    // 1. Empty gpu_classes -> frame JoinRequest at PROTOCOL_VERSION (v1)
    let probe_no_gpu = HostProbe {
        arch: HostArch::X86_64,
        cpu_feature_fingerprint: [0u8; 32],
        total_memory_mib: 8192,
        total_cpu_millis: 4000,
        has_kvm: true,
        vivid: false,
        vivid_partial_restore: false,
        reclaimable: false,
        reclaim_notice_ms: 0,
        gpu_count: 0,
        kernel_major: 6,
        kernel_minor: 8,
        page_size_bytes: 4096,
        user_va_bits: 48,
        warden_build_digest: [0u8; 32],
        gpu_topology: rvisor_protocol::GpuTopologySummary::default(),
        gpu_classes: Vec::new(),
        vivid_machine_view_digest: [0; 32],
        vivid_cpu_tags: Vec::new(),
    };
    let v_no_gpu = join_request_frame_version(&probe_no_gpu);
    assert_eq!(v_no_gpu, PROTOCOL_VERSION);

    let join_v1 = WorkerMessage::JoinRequest(JoinRequest {
        min_protocol_version: PROTOCOL_VERSION,
        max_protocol_version: PROTOCOL_VERSION,
        identity: "w-cpu".into(),
        listen_addr: "127.0.0.1:9000".into(),
        tunnel_addr: String::new(),
        probe: probe_no_gpu,
    });
    let frame_v1 = join_v1
        .encode_frame_with_version(v_no_gpu, 1)
        .expect("encode v1 JoinRequest");
    let hdr_v1 = FrameHeader::decode(&frame_v1[..FrameHeader::WIRE_LEN]).expect("decode hdr v1");
    assert_eq!(hdr_v1.version, PROTOCOL_VERSION);
    let decoded_v1 = WorkerMessage::decode_payload(
        hdr_v1.version,
        hdr_v1.msg_type,
        &frame_v1[FrameHeader::WIRE_LEN..],
    )
    .expect("decode v1 payload");
    match decoded_v1 {
        WorkerMessage::JoinRequest(req) => {
            assert!(req.probe.gpu_classes.is_empty());
            assert_eq!(req.probe.gpu_count, 0);
        }
        other => panic!("expected JoinRequest, got {other:?}"),
    }

    // 2. Non-empty gpu_classes -> frame JoinRequest at PROTOCOL_VERSION
    let probe_with_gpu = HostProbe {
        arch: HostArch::X86_64,
        cpu_feature_fingerprint: [0u8; 32],
        total_memory_mib: 32768,
        total_cpu_millis: 8000,
        has_kvm: true,
        vivid: false,
        vivid_partial_restore: false,
        reclaimable: false,
        reclaim_notice_ms: 0,
        gpu_count: u16::try_from(classes.len()).unwrap(),
        kernel_major: 6,
        kernel_minor: 8,
        page_size_bytes: 4096,
        user_va_bits: 48,
        warden_build_digest: [0u8; 32],
        gpu_topology: rvisor_protocol::GpuTopologySummary::default(),
        gpu_classes: classes.clone(),
        vivid_machine_view_digest: [0; 32],
        vivid_cpu_tags: Vec::new(),
    };
    let v_with_gpu = join_request_frame_version(&probe_with_gpu);
    assert_eq!(v_with_gpu, PROTOCOL_VERSION);
    assert_eq!(v_with_gpu, PROTOCOL_VERSION);

    let join_v4 = WorkerMessage::JoinRequest(JoinRequest {
        min_protocol_version: PROTOCOL_VERSION,
        max_protocol_version: PROTOCOL_VERSION,
        identity: "w-gpu".into(),
        listen_addr: "127.0.0.1:9001".into(),
        tunnel_addr: String::new(),
        probe: probe_with_gpu,
    });
    let frame_v4 = join_v4
        .encode_frame_with_version(v_with_gpu, 2)
        .expect("encode v4 JoinRequest");
    let hdr_v4 = FrameHeader::decode(&frame_v4[..FrameHeader::WIRE_LEN]).expect("decode hdr v4");
    assert_eq!(hdr_v4.version, PROTOCOL_VERSION);
    let decoded_v4 = WorkerMessage::decode_payload(
        hdr_v4.version,
        hdr_v4.msg_type,
        &frame_v4[FrameHeader::WIRE_LEN..],
    )
    .expect("decode v4 payload");
    match decoded_v4 {
        WorkerMessage::JoinRequest(req) => {
            assert_eq!(req.probe.gpu_classes, classes);
            assert_eq!(req.probe.gpu_count, 2);
        }
        other => panic!("expected JoinRequest, got {other:?}"),
    }
}

#[test]
fn warden_gpu_flags_roundtrip_with_guest_identity_mig_and_driver_layer() {
    let dir = TempDir::new("gpu11-flags");
    let sysfs = dir.path().join("sysfs");
    let (whole_slot, mig_slot) = setup_synthetic_nvidia_sysfs(&sysfs);
    let cgroup_parent = dir.path().join("cgroup");
    let state_dir = dir.path().join("state");
    let driver_layer = dir.path().join("nvidia-driver-580");
    fs::create_dir_all(&cgroup_parent).unwrap();
    fs::create_dir_all(&state_dir).unwrap();
    fs::create_dir_all(&driver_layer).unwrap();

    let broker_bin = write_executable_script(
        dir.path(),
        "fake-gpuio.sh",
        "#!/bin/sh\necho READY\nexec sleep 60\n",
    );
    let (uid, gid) = non_root_uid_gid();
    let factory = MockCgroupFactory::new();

    let mut cfg = GpuBrokerConfig::new(&cgroup_parent, &state_dir, &broker_bin, uid, gid);
    cfg.sysfs_root = sysfs.clone();
    cfg.nvidia_driver_layer = Some(driver_layer.clone());

    let mgr = Arc::new(GpuBrokerManager::with_cgroup_factory(
        cfg,
        Arc::new(factory),
    ));
    let mut guard = BrokerCleanupGuard::new(Arc::clone(&mgr));

    // Whole GPU: checkpointable == true, initial_gpu_bytes == 0, --nvidia-driver-layer emitted
    let whole_job = JobId::new(1, 101);
    guard.track(whole_job);
    let whole_handle = mgr
        .spawn_for_job(whole_job, &[whole_slot])
        .expect("spawn whole GPU broker");
    assert!(whole_handle.is_checkpointable);
    assert_eq!(whole_handle.initial_gpu_bytes, 0);
    let whole_args = whole_handle.warden_flags.to_args();
    assert!(
        whole_args
            .windows(2)
            .any(|w| { w[0] == "--nvidia-driver-layer" && w[1] == driver_layer.to_string_lossy() })
    );
    assert!(whole_args.windows(2).any(|w| w[0] == "--gpu-broker"));
    assert!(
        whole_args
            .windows(2)
            .any(|w| w[0] == "--nvidia-driver" && w[1] == "580.196.11")
    );

    // MIG slice: checkpointable == false, --nvidia-gpu carries `mig=1:0`
    let mig_job = JobId::new(1, 102);
    guard.track(mig_job);
    let mig_handle = mgr
        .spawn_for_job(mig_job, &[mig_slot])
        .expect("spawn MIG broker");
    assert!(!mig_handle.is_checkpointable);
    assert_eq!(mig_handle.initial_gpu_bytes, 0);
    let mig_args = mig_handle.warden_flags.to_args();
    let mig_gpu_arg = mig_args
        .windows(2)
        .find(|w| w[0] == "--nvidia-gpu")
        .map(|w| w[1].clone())
        .expect("--nvidia-gpu arg");
    assert!(
        mig_gpu_arg.contains("mig=1:0"),
        "expected mig=1:0 in {mig_gpu_arg}"
    );

    // Verify `format_nvidia_gpu_spec` with guest-uuid, guest-pci, and mig parses cleanly
    // through `rvisor_warden_gpu::sandbox::GpuFlags::resolve()`.
    let inv = host_gpu_inventory(&sysfs).expect("synthetic inventory");
    let mig_gpu = inv
        .nvidia
        .as_ref()
        .expect("nvidia host")
        .gpus
        .iter()
        .find(|g| g.device.minor == 2)
        .expect("mig gpu minor 2 in synthetic inventory");
    let guest_uuid = parse_gpu_uuid("GPU-99999999-8888-7777-6666-555555555555").unwrap();
    let spec = format_nvidia_gpu_spec(mig_gpu, &mig_slot, Some(guest_uuid), Some("0000:00:04.0"))
        .expect("format spec");

    let mut flags = GpuFlags::default();
    flags
        .set(
            "--gpu-broker",
            mig_handle.socket_path.to_string_lossy().into_owned(),
        )
        .unwrap();
    flags.set("--nvidia-driver", "580.196.11".into()).unwrap();
    flags
        .set(
            "--nvidia-driver-layer",
            driver_layer.to_string_lossy().into_owned(),
        )
        .unwrap();
    flags.set("--nvidia-gpu", spec).unwrap();

    let resolved = flags
        .resolve()
        .expect("GpuFlags::resolve")
        .expect("Some(SandboxGpus)");
    match resolved.devices {
        SandboxDevices::Nvidia {
            driver_layer: resolved_layer,
            gpus,
            ..
        } => {
            assert_eq!(gpus.len(), 1);
            assert_eq!(gpus[0].guest_uuid, Some(guest_uuid));
            assert_eq!(
                gpus[0].guest_pci,
                Some(PciLocation {
                    domain: 0,
                    bus: 0,
                    slot: 4,
                    function: 0,
                })
            );
            let mig_slice = gpus[0].mig_slice.as_ref().expect("mig_slice");
            assert_eq!(mig_slice.gi_id, 1);
            assert_eq!(mig_slice.ci_id, 0);
            assert_eq!(resolved_layer.as_deref(), Some(driver_layer.as_path()));
        }
        other => panic!("expected SandboxDevices::Nvidia, got {other:?}"),
    }
}

#[test]
fn persisted_clean_mark_survives_restart_and_cleanup_waits_for_broker_before_scrub() {
    let dir = TempDir::new("gpu11-clean-marks");
    let mark_dir = dir.path().join("clean-marks");
    let uuid0 = parse_gpu_uuid("GPU-11111111-2222-3333-4444-555555555555").unwrap();
    let slot = GpuSlotKey::whole_gpu(0, uuid0);

    // 1. Fresh boot with no clean mark -> starts Dirty; after scrub -> Clean.
    {
        let adapter = PersistedGpuScrubAdapter::open(
            [slot],
            "boot-1",
            &mark_dir,
            Box::new(MockGpuScrubber::new()),
            Box::new(MockGpuHealthChecker::new()),
        )
        .expect("init adapter");
        assert_eq!(
            adapter.slot_state(&slot),
            Some(GpuLeaseState::Dirty {
                reason: DirtyReason::ColdStartNoCleanMark,
            })
        );
        let scrubbed = adapter.scrub_all_dirty();
        assert_eq!(scrubbed.len(), 1);
        assert!(adapter.slot_state(&slot).unwrap().is_clean());
    }

    // 2. Restart with the same boot_id -> persisted clean mark keeps slot Clean.
    {
        let adapter = PersistedGpuScrubAdapter::open(
            [slot],
            "boot-1",
            &mark_dir,
            Box::new(MockGpuScrubber::new()),
            Box::new(MockGpuHealthChecker::new()),
        )
        .expect("reopen adapter same boot");
        assert!(adapter.slot_state(&slot).unwrap().is_clean());
    }

    // 3. Restart with a new boot_id -> clean mark is stale, slot starts Dirty.
    {
        let adapter = PersistedGpuScrubAdapter::open(
            [slot],
            "boot-2",
            &mark_dir,
            Box::new(MockGpuScrubber::new()),
            Box::new(MockGpuHealthChecker::new()),
        )
        .expect("reopen adapter new boot");
        assert!(adapter.slot_state(&slot).unwrap().is_dirty());
    }

    // 4. Verify GpuCleanupHook strictly cleans up broker BEFORE scrubbing/releasing slot.
    let events: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));

    #[derive(Debug)]
    struct RecordingCleaner(Arc<Mutex<Vec<&'static str>>>);
    impl GpuBrokerCleaner for RecordingCleaner {
        fn cleanup_job_broker(&self, _job_id: JobId) -> Result<bool, String> {
            self.0.lock().unwrap().push("broker_cleanup");
            Ok(true)
        }
    }

    #[derive(Debug)]
    struct RecordingAdapter(Arc<Mutex<Vec<&'static str>>>);
    impl GpuScrubAdapter for RecordingAdapter {
        fn on_job_assign(&self, _job_id: JobId, _gpu_minors: &[u32]) -> Result<(), String> {
            Ok(())
        }
        fn register_gpuio_broker(&self, _job_id: JobId, _socket_path: PathBuf) {}
        fn on_job_cleanup(&self, job_id: JobId, _reason: GpuCleanupReason) -> GpuCleanupReport {
            self.0.lock().unwrap().push("slot_release_and_scrub");
            GpuCleanupReport {
                job_id,
                slots_marked_dirty: 1,
                brokers_detached: 1,
            }
        }
        fn on_worker_drain(&self) -> usize {
            0
        }
    }

    let hook = GpuCleanupHook::new(Arc::new(RecordingAdapter(Arc::clone(&events))))
        .with_broker_cleaner(Arc::new(RecordingCleaner(Arc::clone(&events))));
    let report = hook.on_job_cleanup(JobId::new(1, 7), GpuCleanupReason::SandboxExited);
    assert_eq!(report.slots_marked_dirty, 1);

    assert_eq!(
        *events.lock().unwrap(),
        vec!["broker_cleanup", "slot_release_and_scrub"],
        "broker teardown MUST complete before slot release/scrub"
    );
}

#[test]
fn exposure_gpu_bytes_updates_tracker_and_triggers_reclaim_pass() {
    // Reclaimable worker with 10s notice, 2s reserve (8s budget), 100 bytes/s drain rate
    // -> max_exposure_bytes = 800, trigger threshold (70%) = 560 bytes.
    let cfg = ExposureConfig::from_worker_flags(true, 10_000, Some(2_000), Some(100));
    let mut tracker = ExposureTracker::new(cfg);
    let job = JobId::new(1, 99);
    tracker.register_job(job, 0, PreemptionOutcome::Move, Instant::now());
    tracker.set_job_extra_exposure(job, 200, 0);
    assert_eq!(tracker.total_exposure_bytes(), 200);
    assert!(!tracker.should_trigger_pass());

    // Add live tracked GPU VRAM exposure while preserving pending_upload_bytes (200).
    tracker.set_job_gpu_bytes(job, 500);
    assert_eq!(tracker.total_exposure_bytes(), 700);
    assert!(
        tracker.should_trigger_pass(),
        "gpu_bytes + pending_upload_bytes above pass trigger must trigger reclaim pass"
    );

    // Lowering gpu_bytes back below threshold clears trigger while preserving pending_upload_bytes.
    tracker.set_job_gpu_bytes(job, 100);
    assert_eq!(tracker.total_exposure_bytes(), 300);
    assert!(!tracker.should_trigger_pass());
}
