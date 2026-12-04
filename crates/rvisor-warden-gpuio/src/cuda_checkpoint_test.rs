use super::*;

#[test]
fn cuda_checkpoint_struct_layouts_match_cuda_13_header() {
    assert_eq!(size_of::<CuCheckpointLockArgs>(), 64);
    assert_eq!(offset_of!(CuCheckpointLockArgs, timeout_ms), 0);
    assert_eq!(offset_of!(CuCheckpointLockArgs, reserved0), 4);
    assert_eq!(offset_of!(CuCheckpointLockArgs, reserved1), 8);

    assert_eq!(size_of::<CuCheckpointCheckpointArgs>(), 64);
    assert_eq!(offset_of!(CuCheckpointCheckpointArgs, reserved), 0);

    assert_eq!(size_of::<CuCheckpointGpuPair>(), 32);
    assert_eq!(offset_of!(CuCheckpointGpuPair, old_uuid), 0);
    assert_eq!(offset_of!(CuCheckpointGpuPair, new_uuid), 16);

    assert_eq!(size_of::<CuCheckpointRestoreArgs>(), 64);
    assert_eq!(offset_of!(CuCheckpointRestoreArgs, gpu_pairs), 0);
    assert_eq!(
        offset_of!(CuCheckpointRestoreArgs, gpu_pairs_count),
        size_of::<*const CuCheckpointGpuPair>()
    );
    assert_eq!(offset_of!(CuCheckpointRestoreArgs, reserved1), 56);

    assert_eq!(size_of::<CuCheckpointUnlockArgs>(), 64);
    assert_eq!(offset_of!(CuCheckpointUnlockArgs, reserved), 0);

    let restore_default = CuCheckpointRestoreArgs::default();
    assert!(restore_default.gpu_pairs.is_null());
    assert_eq!(restore_default.gpu_pairs_count, 0);
    assert!(restore_default.reserved.iter().all(|&b| b == 0));
    assert_eq!(restore_default.reserved1, 0);
}

#[test]
fn cu_result_mapping_covers_known_and_unknown_codes() {
    assert_eq!(map_cu_result(CUDA_SUCCESS, "op"), Ok(()));
    assert_eq!(
        map_cu_result(CUDA_ERROR_OUT_OF_MEMORY, "op"),
        Err(CudaCheckpointError::OutOfMemory)
    );
    assert_eq!(
        map_cu_result(CUDA_ERROR_ILLEGAL_STATE, "op"),
        Err(CudaCheckpointError::InvalidState)
    );
    assert_eq!(
        map_cu_result(CUDA_ERROR_NOT_READY, "checkpoint"),
        Err(CudaCheckpointError::DriverError {
            code: CUDA_ERROR_NOT_READY,
            op: "checkpoint",
        })
    );
    assert_eq!(
        map_cu_result(CUDA_ERROR_TIMEOUT, "restore"),
        Err(CudaCheckpointError::DriverError {
            code: CUDA_ERROR_TIMEOUT,
            op: "restore",
        })
    );
    assert_eq!(
        map_cu_lock_result(CUDA_ERROR_NOT_READY, "lock"),
        Err(CudaCheckpointError::Timeout)
    );
    assert_eq!(
        map_cu_lock_result(CUDA_ERROR_TIMEOUT, "lock"),
        Err(CudaCheckpointError::Timeout)
    );
    assert_eq!(
        map_cu_result(CUDA_ERROR_NOT_SUPPORTED, "op"),
        Err(CudaCheckpointError::NotSupported)
    );
    assert_eq!(
        map_cu_result(CUDA_ERROR_INVALID_VALUE, "lock"),
        Err(CudaCheckpointError::DriverError {
            code: CUDA_ERROR_INVALID_VALUE,
            op: "lock",
        })
    );
    assert_eq!(
        map_cu_result(CUDA_ERROR_INVALID_CONTEXT, "checkpoint"),
        Err(CudaCheckpointError::DriverError {
            code: CUDA_ERROR_INVALID_CONTEXT,
            op: "checkpoint",
        })
    );
    assert_eq!(
        map_cu_result(CUDA_ERROR_UNKNOWN, "unlock"),
        Err(CudaCheckpointError::DriverError {
            code: CUDA_ERROR_UNKNOWN,
            op: "unlock",
        })
    );
}

#[test]
fn state_enum_roundtrips() {
    assert_eq!(
        CuCheckpointState::try_from_u32(0),
        Some(CuCheckpointState::Running)
    );
    assert_eq!(
        CuCheckpointState::try_from_u32(1),
        Some(CuCheckpointState::Locked)
    );
    assert_eq!(
        CuCheckpointState::try_from_u32(2),
        Some(CuCheckpointState::Checkpointed)
    );
    assert_eq!(
        CuCheckpointState::try_from_u32(3),
        Some(CuCheckpointState::Failed)
    );
    assert_eq!(CuCheckpointState::try_from_u32(4), None);
    assert_eq!(CuCheckpointState::Running.to_string(), "running");
    assert_eq!(CuCheckpointState::Locked.to_string(), "locked");
    assert_eq!(CuCheckpointState::Checkpointed.to_string(), "checkpointed");
    assert_eq!(CuCheckpointState::Failed.to_string(), "failed");
}

#[test]
fn validate_pid_rejects_zero_and_negative() {
    assert_eq!(validate_pid(0), Err(CudaCheckpointError::InvalidPid));
    assert_eq!(validate_pid(-1), Err(CudaCheckpointError::InvalidPid));
    assert_eq!(validate_pid(i32::MIN), Err(CudaCheckpointError::InvalidPid));
    assert_eq!(validate_pid(1), Ok(1));
    assert_eq!(validate_pid(4242), Ok(4242));
}

#[test]
fn missing_library_returns_unavailable_or_not_supported() {
    // SAFETY: `libcuda_nonexistent_rvisor_test.so` does not exist so `dlopen` fails before
    // any symbol resolution or FFI call.
    let err =
        unsafe { LibcudaCheckpoint::open_with_library_name(c"libcuda_nonexistent_rvisor_test.so") }
            .unwrap_err();
    #[cfg(target_os = "linux")]
    assert!(
        matches!(err, CudaCheckpointError::LibraryUnavailable(_)),
        "expected LibraryUnavailable, got {err:?}"
    );
    #[cfg(not(target_os = "linux"))]
    assert_eq!(err, CudaCheckpointError::NotSupported);
}

#[cfg(target_os = "linux")]
#[test]
fn invalid_pid_is_rejected_before_ffi_when_libcuda_loads() {
    // Only runs the PID checks against a real handle if libcuda.so.1 is present
    // on the host; otherwise verifies `open()` fails cleanly without panicking.
    match LibcudaCheckpoint::open() {
        Ok(lib) => {
            for bad_pid in [0, -1, i32::MIN] {
                assert_eq!(lib.get_state(bad_pid), Err(CudaCheckpointError::InvalidPid));
                assert_eq!(
                    lib.get_restore_tid(bad_pid),
                    Err(CudaCheckpointError::InvalidPid)
                );
                assert_eq!(lib.lock(bad_pid, 100), Err(CudaCheckpointError::InvalidPid));
                assert_eq!(
                    lib.checkpoint(bad_pid),
                    Err(CudaCheckpointError::InvalidPid)
                );
                assert_eq!(
                    lib.restore(bad_pid, &[]),
                    Err(CudaCheckpointError::InvalidPid)
                );
                assert_eq!(lib.unlock(bad_pid), Err(CudaCheckpointError::InvalidPid));
            }
        }
        Err(
            CudaCheckpointError::LibraryUnavailable(_)
            | CudaCheckpointError::SymbolMissing(_)
            | CudaCheckpointError::NotSupported
            | CudaCheckpointError::DriverError { .. },
        ) => {}
        Err(other) => panic!("unexpected error opening libcuda.so.1: {other:?}"),
    }
}
