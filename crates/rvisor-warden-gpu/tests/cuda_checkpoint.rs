#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::time::Duration;

use rvisor_warden_gpu::cuda_checkpoint::{
    CuCheckpointState, CudaCheckpointCliDriver, DEFAULT_CUDA_CHECKPOINT_BIN, build_checkpoint_args,
    build_get_restore_tid_args, build_get_state_args, build_lock_args, build_restore_args,
    build_unlock_args, duration_to_timeout_ms, format_device_map, parse_checkpoint_state,
    parse_restore_tid, remapping_to_uuid_pairs, tgid_to_pid,
};
use rvisor_warden_gpu::nvidia::GpuUuid;
use rvisor_warden_gpu::snapshot::{
    CheckpointArtifact, CheckpointStorageMode, CudaCheckpointDriver, CudaDriverError,
    DeviceMappingFault, DeviceRemapping, SandboxProcessControl, SnapshotError, TaskInfo,
};

#[derive(Default)]
struct DummyProcessControl;

impl SandboxProcessControl for DummyProcessControl {
    fn all_tasks(&self) -> Vec<TaskInfo> {
        Vec::new()
    }
    fn pause_process(&mut self, _tgid: u32) -> Result<(), SnapshotError> {
        Ok(())
    }
    fn resume_process(&mut self, _tgid: u32) -> Result<(), SnapshotError> {
        Ok(())
    }
    fn stop_the_world(&mut self) -> Result<(), SnapshotError> {
        Ok(())
    }
    fn resume_all(&mut self) -> Result<(), SnapshotError> {
        Ok(())
    }
    fn base_memory_limit_bytes(&self) -> u64 {
        0
    }
    fn memory_headroom_bytes(&self) -> u64 {
        0
    }
    fn memory_usage_bytes(&self) -> u64 {
        0
    }
    fn spill_window_bytes(&self) -> Option<u64> {
        None
    }
    fn set_spill_window(&mut self, _window_bytes: Option<u64>) {}
    fn spilled_bytes(&self) -> u64 {
        0
    }
    fn set_memory_headroom(&mut self, _headroom_bytes: u64) {}
    fn allocate_guest_anonymous_ram(&mut self, _bytes: u64) -> Result<(), SnapshotError> {
        Ok(())
    }
    fn free_guest_anonymous_ram(&mut self, _bytes: u64) {}
    fn park_faulted_task(&mut self, _tid: u32, _fault_addr: u64) {}
    fn unpark_all_tasks(&mut self) -> Vec<u32> {
        Vec::new()
    }
    fn parked_tasks(&self) -> Vec<u32> {
        Vec::new()
    }
    fn drain_device_mapping_faults(&mut self) -> Vec<DeviceMappingFault> {
        Vec::new()
    }
    fn report_device_mapping_fault(&mut self, _fault: DeviceMappingFault) {}
}

fn uuid(seed: u8) -> GpuUuid {
    GpuUuid::from_bytes([
        seed,
        seed.wrapping_add(1),
        seed.wrapping_add(2),
        seed.wrapping_add(3),
        seed.wrapping_add(4),
        seed.wrapping_add(5),
        seed.wrapping_add(6),
        seed.wrapping_add(7),
        seed.wrapping_add(8),
        seed.wrapping_add(9),
        seed.wrapping_add(10),
        seed.wrapping_add(11),
        seed.wrapping_add(12),
        seed.wrapping_add(13),
        seed.wrapping_add(14),
        seed.wrapping_add(15),
    ])
}

#[test]
fn timeout_rounding_and_saturation() {
    assert_eq!(duration_to_timeout_ms(Duration::ZERO), 0);
    assert_eq!(duration_to_timeout_ms(Duration::from_nanos(1)), 1);
    assert_eq!(duration_to_timeout_ms(Duration::from_micros(999)), 1);
    assert_eq!(duration_to_timeout_ms(Duration::from_millis(1)), 1);
    assert_eq!(duration_to_timeout_ms(Duration::from_millis(5_000)), 5_000);
    assert_eq!(
        duration_to_timeout_ms(Duration::from_millis(u64::from(u32::MAX) + 10_000)),
        u32::MAX
    );
    assert_eq!(duration_to_timeout_ms(Duration::MAX), u32::MAX);
}

#[test]
fn tgid_validation_rejects_zero_and_overflow() {
    assert!(matches!(
        tgid_to_pid(0),
        Err(CudaDriverError::OperationFailed { tgid: 0, .. })
    ));
    assert!(matches!(
        tgid_to_pid(u32::MAX),
        Err(CudaDriverError::OperationFailed { tgid: u32::MAX, .. })
    ));
    assert_eq!(tgid_to_pid(1), Ok(1));
    assert_eq!(tgid_to_pid(i32::MAX as u32), Ok(i32::MAX));
}

#[test]
fn remapping_to_uuid_pairs_filters_identity_and_preserves_all_when_remapped() {
    let u0 = uuid(0x10);
    let u1 = uuid(0x20);
    let u2 = uuid(0x30);

    // Empty remapping -> empty slice.
    assert!(remapping_to_uuid_pairs(&DeviceRemapping::default()).is_empty());

    // Single-GPU identity -> empty slice (passes gpuPairs = NULL).
    let id1 = DeviceRemapping::identity(&[u0]);
    assert!(remapping_to_uuid_pairs(&id1).is_empty());
    assert_eq!(format_device_map(&id1), None);

    // Multi-GPU identity -> empty slice.
    let id2 = DeviceRemapping::identity(&[u0, u1]);
    assert!(remapping_to_uuid_pairs(&id2).is_empty());
    assert_eq!(format_device_map(&id2), None);

    // Multi-GPU with one remapped and one unchanged -> passes EVERY pair.
    let mut map = BTreeMap::new();
    map.insert(u0, u0);
    map.insert(u1, u2);
    let remapped = DeviceRemapping { uuid_map: map };
    let pairs = remapping_to_uuid_pairs(&remapped);
    assert_eq!(
        pairs,
        vec![
            (*u0.as_bytes(), *u0.as_bytes()),
            (*u1.as_bytes(), *u2.as_bytes())
        ]
    );

    let cli_map = format_device_map(&remapped).expect("non-identity map");
    assert_eq!(cli_map, format!("{u0}={u0},{u1}={u2}"));
}

#[test]
fn cli_arg_builders_match_cuda_checkpoint_flags() {
    let u0 = uuid(0x00);
    let u1 = uuid(0x80);

    assert_eq!(
        build_lock_args(4242, Duration::from_millis(5_000)),
        vec!["--action", "lock", "--pid", "4242", "--timeout", "5000"]
    );
    assert_eq!(
        build_lock_args(4242, Duration::from_micros(200)),
        vec!["--action", "lock", "--pid", "4242", "--timeout", "1"]
    );
    assert_eq!(
        build_checkpoint_args(4242),
        vec!["--action", "checkpoint", "--pid", "4242"]
    );
    assert_eq!(
        build_unlock_args(4242),
        vec!["--action", "unlock", "--pid", "4242"]
    );
    assert_eq!(
        build_get_restore_tid_args(4242),
        vec!["--get-restore-tid", "--pid", "4242"]
    );
    assert_eq!(
        build_get_state_args(4242),
        vec!["--get-state", "--pid", "4242"]
    );

    // Identity restore omits --device-map.
    let id = DeviceRemapping::identity(&[u0]);
    assert_eq!(
        build_restore_args(4242, &id),
        vec!["--action", "restore", "--pid", "4242"]
    );

    // Remapped restore includes --device-map with GPU-xxxxxxxx-... formatting.
    let mut map = BTreeMap::new();
    map.insert(u0, u1);
    let remapped = DeviceRemapping { uuid_map: map };
    assert_eq!(
        build_restore_args(4242, &remapped),
        vec![
            "--action",
            "restore",
            "--pid",
            "4242",
            "--device-map",
            &format!("{u0}={u1}"),
        ]
    );
    assert!(u0.to_string().starts_with("GPU-"));
    assert_eq!(u0.to_string().len(), 40);
}

#[test]
fn cli_output_parsers_handle_valid_and_invalid_inputs() {
    assert_eq!(
        parse_checkpoint_state("running\n"),
        Ok(CuCheckpointState::Running)
    );
    assert_eq!(
        parse_checkpoint_state("  LOCKED \r\n"),
        Ok(CuCheckpointState::Locked)
    );
    assert_eq!(
        parse_checkpoint_state("Checkpointed"),
        Ok(CuCheckpointState::Checkpointed)
    );
    assert_eq!(
        parse_checkpoint_state("failed"),
        Ok(CuCheckpointState::Failed)
    );
    assert!(parse_checkpoint_state("").is_err());
    assert!(parse_checkpoint_state("unknown").is_err());

    assert_eq!(parse_restore_tid("12345\n"), Ok(12345));
    assert_eq!(parse_restore_tid("  42 "), Ok(42));
    assert!(parse_restore_tid("0").is_err());
    assert!(parse_restore_tid("-1").is_err());
    assert!(parse_restore_tid("not-a-pid").is_err());
    assert!(parse_restore_tid("").is_err());
}

#[test]
fn cli_driver_defaults_error_paths_and_custom_storage_refusal() {
    let default_cli = CudaCheckpointCliDriver::default();
    assert_eq!(
        default_cli.binary_path().to_str(),
        Some(DEFAULT_CUDA_CHECKPOINT_BIN)
    );
    assert!(!default_cli.uses_job_file_ipc());

    let mut cli = CudaCheckpointCliDriver::new("/nonexistent/rvisor-cuda-checkpoint-test-bin");
    let mut ctrl = DummyProcessControl;

    // CustomStorage refused immediately before spawning.
    let err = cli
        .checkpoint_process(1234, CheckpointStorageMode::CustomStorage, &mut ctrl, None)
        .unwrap_err();
    assert!(matches!(err, CudaDriverError::StorageError(_)));

    // Missing binary fails cleanly on lock, checkpoint, restore, unlock, get_restore_tid, get_state.
    assert!(matches!(
        cli.lock_process(1234, Duration::from_millis(500)),
        Err(CudaDriverError::LockFailed { tgid: 1234, .. })
    ));
    assert!(matches!(
        cli.checkpoint_process(1234, CheckpointStorageMode::GuestRam, &mut ctrl, None),
        Err(CudaDriverError::OperationFailed { tgid: 1234, .. })
    ));
    let artifact = CheckpointArtifact {
        tgid: 1234,
        opaque_driver_bytes: Vec::new(),
        guest_ram_bytes: 0,
        custom_extents: Vec::new(),
    };
    assert!(matches!(
        cli.restore_process(
            1234,
            &artifact,
            &DeviceRemapping::default(),
            &mut ctrl,
            None
        ),
        Err(CudaDriverError::OperationFailed { tgid: 1234, .. })
    ));
    // Mismatched artifact tgid fails before spawning.
    let wrong_artifact = CheckpointArtifact {
        tgid: 9999,
        opaque_driver_bytes: Vec::new(),
        guest_ram_bytes: 0,
        custom_extents: Vec::new(),
    };
    assert!(matches!(
        cli.restore_process(
            1234,
            &wrong_artifact,
            &DeviceRemapping::default(),
            &mut ctrl,
            None
        ),
        Err(CudaDriverError::OperationFailed { tgid: 1234, .. })
    ));
    assert!(matches!(
        cli.unlock_process(1234),
        Err(CudaDriverError::OperationFailed { tgid: 1234, .. })
    ));
    assert!(matches!(
        cli.get_restore_thread_id(1234),
        Err(CudaDriverError::OperationFailed { tgid: 1234, .. })
    ));
    assert!(matches!(
        cli.get_state(1234),
        Err(CudaDriverError::OperationFailed { tgid: 1234, .. })
    ));
}

#[cfg(target_os = "linux")]
#[test]
fn libcuda_driver_custom_storage_refusal_when_available() {
    use rvisor_warden_gpu::cuda_checkpoint::LibcudaCheckpointDriver;

    let Ok(mut driver) = LibcudaCheckpointDriver::open() else {
        // CPU-only / no-driver host: cleanly skip.
        return;
    };
    assert!(!driver.uses_job_file_ipc());
    let mut ctrl = DummyProcessControl;
    let err = driver
        .checkpoint_process(1234, CheckpointStorageMode::CustomStorage, &mut ctrl, None)
        .unwrap_err();
    assert!(matches!(err, CudaDriverError::StorageError(_)));

    // Mismatched artifact tgid fails before FFI.
    let wrong_artifact = CheckpointArtifact {
        tgid: 9999,
        opaque_driver_bytes: Vec::new(),
        guest_ram_bytes: 0,
        custom_extents: Vec::new(),
    };
    assert!(matches!(
        driver.restore_process(
            1234,
            &wrong_artifact,
            &DeviceRemapping::default(),
            &mut ctrl,
            None
        ),
        Err(CudaDriverError::OperationFailed { tgid: 1234, .. })
    ));
}

#[cfg(unix)]
#[test]
fn cli_lock_classifies_non_timeout_vs_timeout_from_child_output_only() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "rvisor-cuda-ckpt-cli-test-{}-{seq}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();

    // Script 1: fails with a non-timeout error even though `--timeout` is in argv.
    let eperm_script = dir.join("fake-eperm.sh");
    fs::write(
        &eperm_script,
        "#!/bin/sh\necho 'Error: OPERATION NOT PERMITTED' >&2\nexit 1\n",
    )
    .unwrap();
    fs::set_permissions(&eperm_script, fs::Permissions::from_mode(0o755)).unwrap();

    let mut eperm_drv = CudaCheckpointCliDriver::new(&eperm_script);
    let err = eperm_drv
        .lock_process(1234, Duration::from_millis(500))
        .unwrap_err();
    assert!(
        matches!(
            err,
            CudaDriverError::LockFailed { tgid: 1234, ref reason }
                if reason.contains("OPERATION NOT PERMITTED")
        ),
        "non-timeout failure must be LockFailed, not LockTimeout; got {err:?}"
    );

    // Script 2: exits non-zero with empty output (like /bin/false) must also be LockFailed.
    let empty_script = dir.join("fake-empty.sh");
    fs::write(&empty_script, "#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(&empty_script, fs::Permissions::from_mode(0o755)).unwrap();

    let mut empty_drv = CudaCheckpointCliDriver::new(&empty_script);
    let err = empty_drv
        .lock_process(1234, Duration::from_millis(500))
        .unwrap_err();
    assert!(
        matches!(err, CudaDriverError::LockFailed { tgid: 1234, .. }),
        "silent non-zero exit must be LockFailed, not LockTimeout; got {err:?}"
    );

    // Script 3: stderr reporting a timeout must classify as LockTimeout.
    let timeout_script = dir.join("fake-timeout.sh");
    fs::write(
        &timeout_script,
        "#!/bin/sh\necho 'CUDA_ERROR_TIMEOUT: lock timed out' >&2\nexit 1\n",
    )
    .unwrap();
    fs::set_permissions(&timeout_script, fs::Permissions::from_mode(0o755)).unwrap();

    let mut timeout_drv = CudaCheckpointCliDriver::new(&timeout_script);
    let err = timeout_drv
        .lock_process(1234, Duration::from_millis(500))
        .unwrap_err();
    assert_eq!(err, CudaDriverError::LockTimeout { tgid: 1234 });

    let _ = fs::remove_dir_all(&dir);
}

/// Live RTX / CUDA checkpoint test gated by `RVISOR_REQUIRE_CUDA_CHECKPOINT=1`
/// and `RVISOR_CUDA_CHECKPOINT_PID=<pid>`.
#[cfg(target_os = "linux")]
#[test]
fn live_cuda_checkpoint_roundtrip() {
    use rvisor_warden_gpu::cuda_checkpoint::LibcudaCheckpointDriver;

    if std::env::var_os("RVISOR_REQUIRE_CUDA_CHECKPOINT").is_none_or(|v| v != "1") {
        println!("skipping live_cuda_checkpoint_roundtrip (RVISOR_REQUIRE_CUDA_CHECKPOINT != 1)");
        return;
    }
    let pid_raw = std::env::var_os("RVISOR_CUDA_CHECKPOINT_PID")
        .expect("RVISOR_REQUIRE_CUDA_CHECKPOINT=1 requires RVISOR_CUDA_CHECKPOINT_PID to be set");
    let pid: u32 = pid_raw
        .to_string_lossy()
        .trim()
        .parse()
        .expect("RVISOR_CUDA_CHECKPOINT_PID must be a valid u32");

    let mut driver =
        LibcudaCheckpointDriver::open().expect("libcuda.so.1 must open for live checkpoint test");
    assert_eq!(
        driver.get_state(pid).expect("initial get_state"),
        CuCheckpointState::Running
    );
    let restore_tid = driver
        .get_restore_thread_id(pid)
        .expect("get_restore_thread_id")
        .expect("restore tid must be Some");
    assert!(restore_tid > 0);

    let mut ctrl = DummyProcessControl;
    driver
        .lock_process(pid, Duration::from_secs(5))
        .expect("lock_process");
    assert_eq!(
        driver.get_state(pid).expect("state after lock"),
        CuCheckpointState::Locked
    );

    let artifact = driver
        .checkpoint_process(pid, CheckpointStorageMode::GuestRam, &mut ctrl, None)
        .expect("checkpoint_process");
    assert_eq!(artifact.tgid, pid);
    assert_eq!(
        driver.get_state(pid).expect("state after checkpoint"),
        CuCheckpointState::Checkpointed
    );

    driver
        .restore_process(pid, &artifact, &DeviceRemapping::default(), &mut ctrl, None)
        .expect("restore_process");
    assert_eq!(
        driver.get_state(pid).expect("state after restore"),
        CuCheckpointState::Locked
    );

    driver.unlock_process(pid).expect("unlock_process");
    assert_eq!(
        driver.get_state(pid).expect("state after unlock"),
        CuCheckpointState::Running
    );
}
