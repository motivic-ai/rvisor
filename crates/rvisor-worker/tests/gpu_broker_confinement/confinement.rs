use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::time::Duration;

use rvisor_protocol::JobId;
use rvisor_warden_gpu::nvidia::GpuUuid;
use rvisor_warden_gpu::sandbox::{GpuFlags, SandboxDevices};
use rvisor_warden_gpu::scrub::GpuSlotKey;
use rvisor_worker::{
    ACCESS_READ, ACCESS_WRITE, DeviceRule, GpuBrokerConfig, GpuBrokerError, GpuBrokerManager,
    resolve_nvidia_driver_profile,
};

use crate::harness::{
    BrokerCleanupGuard, MockCgroupFactory, MockCgroupOp, new_temp_dir, non_root_uid_gid,
    setup_mock_nvidia_sysfs, write_fake_broker_script, write_file,
};

#[test]
fn refuses_root_uid_and_empty_slots() {
    let tmp = new_temp_dir("rvisor-gpu-broker-root");
    let sysfs = tmp.path().join("sysfs");
    let (slot0, _) = setup_mock_nvidia_sysfs(&sysfs, false);
    let factory = Arc::new(MockCgroupFactory::new());

    let mut cfg = GpuBrokerConfig::new(
        tmp.path().join("cgroup"),
        tmp.path().join("state"),
        "/bin/true",
        0, // root uid MUST be refused
        0,
    );
    cfg.sysfs_root = sysfs;

    let mgr = GpuBrokerManager::with_cgroup_factory(cfg, factory.clone());
    let err = mgr
        .prepare_and_spawn(JobId::new(1, 1), &[slot0])
        .expect_err("uid 0 must be refused");
    assert!(
        matches!(err, GpuBrokerError::RootUidRefused),
        "expected RootUidRefused, got {err:?}"
    );
    assert!(factory.ops().is_empty(), "must not create cgroup on uid 0");

    let err_empty = mgr
        .prepare_and_spawn(JobId::new(1, 2), &[])
        .expect_err("empty slots must be refused");
    assert!(matches!(err_empty, GpuBrokerError::EmptySlots));
}

#[test]
fn refuses_gpu_in_gpu_errors() {
    let tmp = new_temp_dir("rvisor-gpu-broker-err");
    let sysfs = tmp.path().join("sysfs");
    let _ = setup_mock_nvidia_sysfs(&sysfs, true);
    let (uid, gid) = non_root_uid_gid();
    let factory = Arc::new(MockCgroupFactory::new());

    let mut cfg = GpuBrokerConfig::new(
        tmp.path().join("cgroup"),
        tmp.path().join("state"),
        "/bin/true",
        uid,
        gid,
    );
    cfg.sysfs_root = sysfs;
    let mgr = GpuBrokerManager::with_cgroup_factory(cfg, factory.clone());

    // Minor 3 corresponds to the errored GPU (0000:03:00.0) in `gpu_errors`.
    let bad_slot = GpuSlotKey::whole_gpu(3, GpuUuid::from_bytes([0x33; 16]));
    let err = mgr
        .prepare_and_spawn(JobId::new(1, 10), &[bad_slot])
        .expect_err("GPU in gpu_errors must be refused");
    assert!(
        matches!(err, GpuBrokerError::GpuInErrorState { .. }),
        "expected GpuInErrorState, got {err:?}"
    );
    assert!(
        err.to_string().contains("0000:03:00.0"),
        "error should name the errored PCI address: {err}"
    );
    assert!(factory.ops().is_empty());
}

#[test]
fn refuses_placement_when_device_cgroup_create_fails() {
    let tmp = new_temp_dir("rvisor-gpu-broker-cgfail");
    let sysfs = tmp.path().join("sysfs");
    let (slot0, _) = setup_mock_nvidia_sysfs(&sysfs, false);
    let (uid, gid) = non_root_uid_gid();
    let factory = Arc::new(MockCgroupFactory::failing_create("EPERM: CAP_BPF required"));

    let mut cfg = GpuBrokerConfig::new(
        tmp.path().join("cgroup"),
        tmp.path().join("state"),
        "/bin/true",
        uid,
        gid,
    );
    cfg.sysfs_root = sysfs;
    let mgr = GpuBrokerManager::with_cgroup_factory(cfg, factory);

    let err = mgr
        .prepare_and_spawn(JobId::new(2, 9), &[slot0])
        .expect_err("cgroup create failure must refuse placement");
    assert!(
        matches!(err, GpuBrokerError::DeviceCgroupCreate { .. }),
        "expected DeviceCgroupCreate, got {err:?}"
    );
    assert!(mgr.list_persisted_records().unwrap().is_empty());
}

#[test]
fn nvidia_and_mig_allowlist_spawn_ready_warden_flags_and_cleanup() {
    let tmp = new_temp_dir("rvisor-gpu-broker-nv");
    let sysfs = tmp.path().join("sysfs");
    let (slot0, slot2_mig) = setup_mock_nvidia_sysfs(&sysfs, false);
    let (uid, gid) = non_root_uid_gid();

    let args_log = tmp.path().join("broker_args.txt");
    let fake_broker = write_fake_broker_script(
        tmp.path(),
        "fake-gpuio.sh",
        &format!(
            "#!/bin/sh\n\
             printf '%s\\n' \"$@\" > \"{}\"\n\
             echo \"READY socket=test arena_base=0x300000000000 arena_size=16777216\"\n\
             exec sleep 30\n",
            args_log.display()
        ),
    );
    // Allow non-root broker uid to write args_log when tests run as root in Docker.
    let _ = fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o777));

    let factory = Arc::new(MockCgroupFactory::new());
    let mut cfg = GpuBrokerConfig::new(
        tmp.path().join("cgroup"),
        tmp.path().join("state"),
        &fake_broker,
        uid,
        gid,
    );
    cfg.sysfs_root = sysfs;
    cfg.ready_timeout = Duration::from_secs(5);

    let mgr = Arc::new(GpuBrokerManager::with_cgroup_factory(cfg, factory.clone()));
    let mut guard = BrokerCleanupGuard::new(Arc::clone(&mgr));

    let job_id = JobId::new(3, 42);
    guard.track(job_id);
    let handle = mgr
        .prepare_and_spawn(job_id, &[slot0, slot2_mig])
        .expect("prepare_and_spawn should succeed");

    // 1. Exact DeviceRule allowlist: nvidiactl (195:255), nvidia-uvm (236:0),
    //    nvidia0 (195:0), nvidia2 (195:2), nvidia-cap12 (510:12), nvidia-cap13 (510:13).
    let rw = ACCESS_READ | ACCESS_WRITE;
    let expected_rules = vec![
        DeviceRule::char(195, 255, rw),
        DeviceRule::char(236, 0, rw),
        DeviceRule::char(195, 0, rw),
        DeviceRule::char(195, 2, rw),
        DeviceRule::char(510, 12, rw),
        DeviceRule::char(510, 13, rw),
    ];
    assert_eq!(handle.device_rules, expected_rules);

    // 2. Verify cgroup create + confine were invoked with exact name and rules.
    let ops = factory.ops();
    assert!(matches!(
        &ops[0],
        MockCgroupOp::Create { name, rules, .. }
            if name == "gpuio-3-42" && rules == &expected_rules
    ));
    assert_eq!(ops[1], MockCgroupOp::Confine(handle.cgroup_path.clone()));

    // 3. Verify broker CLI invocation received `--personality gpuio --socket ... --job-id job-001g00000000001a`.
    let recorded_args = fs::read_to_string(&args_log).expect("read broker args");
    let arg_lines: Vec<&str> = recorded_args.lines().collect();
    assert_eq!(
        arg_lines,
        vec![
            "--personality",
            "gpuio",
            "--socket",
            handle.socket_path.to_str().unwrap(),
            "--job-id",
            "job-001g00000000001a",
        ]
    );

    // 4. Verify exact #489 WardenGpuFlags and that rvisor-warden-gpu's own GpuFlags parser accepts them!
    assert_eq!(
        handle.warden_flags.nvidia_driver.as_deref(),
        Some("580.196.11")
    );
    assert_eq!(handle.warden_flags.nvidia_gpus.len(), 2);
    assert!(
        handle.warden_flags.nvidia_gpus[0].contains("pci=0000:01:00.0"),
        "pci= is required: {:?}",
        handle.warden_flags.nvidia_gpus[0]
    );
    assert!(handle.warden_flags.nvidia_gpus[0].contains("pci-id=10de:2330"));
    assert!(handle.warden_flags.nvidia_gpus[1].contains("pci=0000:02:00.0"));

    let raw_args = handle.warden_flags.to_args();
    let mut parsed_flags = GpuFlags::default();
    let mut iter = raw_args.iter();
    while let Some(flag) = iter.next() {
        let val = iter.next().expect("flag value");
        parsed_flags
            .set(flag, val.clone())
            .expect("GpuFlags::set must accept emitted flag");
    }
    let resolved = parsed_flags
        .resolve()
        .expect("GpuFlags::resolve must accept emitted flags")
        .expect("Some(SandboxGpus)");
    assert_eq!(resolved.broker, handle.socket_path);
    match resolved.devices {
        SandboxDevices::Nvidia { driver, gpus, .. } => {
            assert_eq!(driver, "580.196.11");
            assert_eq!(gpus.len(), 2);
            assert_eq!(gpus[0].host_minor, 0);
            assert_eq!(gpus[0].pci_bus, 1);
            assert_eq!(gpus[1].host_minor, 2);
            assert_eq!(gpus[1].pci_bus, 2);
        }
        other => panic!("expected SandboxDevices::Nvidia, got {other:?}"),
    }

    // 5. Verify persisted record exists on disk.
    let persisted = mgr
        .load_record(job_id)
        .unwrap()
        .expect("persisted record must exist");
    assert_eq!(persisted.job_id, job_id);
    assert_eq!(persisted.cgroup_path, handle.cgroup_path);
    assert_eq!(persisted.socket_path, handle.socket_path);
    assert_eq!(persisted.pid, Some(handle.pid));

    // 6. Cleanup performs adopt -> kill -> reap -> remove and clears persisted record.
    assert!(mgr.cleanup_job(job_id).expect("cleanup_job"));
    assert!(mgr.load_record(job_id).unwrap().is_none());
    let ops_after = factory.ops();
    assert_eq!(
        &ops_after[2..],
        &[
            MockCgroupOp::Adopt(handle.cgroup_path.clone()),
            MockCgroupOp::Kill(handle.cgroup_path.clone()),
            MockCgroupOp::Remove(handle.cgroup_path.clone()),
        ]
    );
}

#[test]
fn nvidia_lease_cannot_use_a_dxg_backend() {
    let tmp = new_temp_dir("rvisor-gpu-broker-dxg");
    let sysfs = tmp.path().join("sysfs");
    let (slot, _) = setup_mock_nvidia_sysfs(&sysfs, false);
    fs::remove_file(sysfs.join("proc/driver/nvidia/version")).unwrap();
    write_file(&sysfs.join("proc/misc"), "122 dxg\n");
    let factory = Arc::new(MockCgroupFactory::new());
    let mut cfg = GpuBrokerConfig::new(
        tmp.path().join("cg"),
        tmp.path().join("state"),
        "/bin/false",
        1,
        1,
    );
    cfg.sysfs_root = sysfs;
    let mgr = GpuBrokerManager::with_cgroup_factory(cfg, factory.clone());
    let err = mgr
        .prepare_and_spawn(JobId::new(4, 7), &[slot])
        .unwrap_err();
    assert!(err.to_string().contains("DXG"), "{err}");
    assert!(factory.ops().is_empty());
}

#[test]
fn failed_broker_before_ready_cleans_up_cgroup_and_leaves_no_record() {
    let tmp = new_temp_dir("rvisor-gpu-broker-early-exit");
    let sysfs = tmp.path().join("sysfs");
    let (slot0, _) = setup_mock_nvidia_sysfs(&sysfs, false);
    let (uid, gid) = non_root_uid_gid();

    let crashing_broker = write_fake_broker_script(
        tmp.path(),
        "crash-broker.sh",
        "#!/bin/sh\necho 'fatal bind error' >&2\nexit 1\n",
    );

    let factory = Arc::new(MockCgroupFactory::new());
    let mut cfg = GpuBrokerConfig::new(
        tmp.path().join("cgroup"),
        tmp.path().join("state"),
        &crashing_broker,
        uid,
        gid,
    );
    cfg.sysfs_root = sysfs;

    let mgr = GpuBrokerManager::with_cgroup_factory(cfg, factory.clone());
    let job_id = JobId::new(5, 1);
    let err = mgr
        .prepare_and_spawn(job_id, &[slot0])
        .expect_err("crashing broker must return error");
    assert!(
        matches!(err, GpuBrokerError::BrokerExitedBeforeReady { .. }),
        "expected BrokerExitedBeforeReady, got {err:?}"
    );
    assert!(err.to_string().contains("fatal bind error"), "{err}");
    assert!(mgr.list_persisted_records().unwrap().is_empty());

    let ops = factory.ops();
    assert!(ops.iter().any(|op| matches!(op, MockCgroupOp::Kill(_))));
    assert!(ops.iter().any(|op| matches!(op, MockCgroupOp::Remove(_))));

    fs::remove_file(crashing_broker).unwrap();
    assert!(matches!(
        mgr.prepare_and_spawn(job_id, &[slot0]),
        Err(GpuBrokerError::SpawnFailed(_))
    ));
    assert!(mgr.load_record(job_id).unwrap().is_none());
}

#[test]
fn resolve_nvidia_driver_profile_maps_exact_unqualified_and_branch_versions() {
    assert_eq!(
        resolve_nvidia_driver_profile("580.196.11").unwrap(),
        "580.196.11"
    );
    assert_eq!(
        resolve_nvidia_driver_profile("580.105.08").unwrap(),
        "580.196.11"
    );
    assert_eq!(
        resolve_nvidia_driver_profile("570.172.08").unwrap(),
        "570.133.07"
    );
    assert!(resolve_nvidia_driver_profile("470.199.02").is_err());
    assert!(resolve_nvidia_driver_profile("not-a-version").is_err());
}
