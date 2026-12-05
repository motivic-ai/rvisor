use rvisor_protocol::SnapshotParts as ProtoParts;
use rvisor_warden_control::error_codes;

use super::active_cuda::{
    GpuActiveContextProbe, SnapshotValidationError, validate_control_snapshot_request_with_probe,
};

struct MockCudaProbe(bool);

impl GpuActiveContextProbe for MockCudaProbe {
    fn has_active_cuda_context(&self) -> bool {
        self.0
    }
}

#[test]
fn gpu_opt_in_allows_pre_cuda_cpu_fs_snapshot() {
    let probe = MockCudaProbe(false);
    assert_eq!(
        validate_control_snapshot_request_with_probe(
            true,
            Some(&probe),
            Some(Ok(())),
            ProtoParts::FS_AND_MEMORY,
        ),
        Ok(())
    );
}

#[test]
fn gpu_opt_in_fails_closed_with_distinct_error_code_on_active_cuda() {
    let probe = MockCudaProbe(true);
    let err = validate_control_snapshot_request_with_probe(
        true,
        Some(&probe),
        Some(Ok(())),
        ProtoParts::FS_AND_MEMORY,
    )
    .expect_err("gpu=False with active CUDA must fail closed");
    assert_eq!(err.error_code(), error_codes::ACTIVE_CUDA_CONTEXT);
    assert!(matches!(err, SnapshotValidationError::ActiveCudaContext(_)));
    assert!(err.message().contains("active CUDA context"));
}

#[test]
fn gpu_opt_in_allows_explicit_gpu_true_when_checkpointable() {
    let probe = MockCudaProbe(true);
    let full_gpu = ProtoParts(ProtoParts::FS_AND_MEMORY.0 | ProtoParts::GPU.0);
    assert_eq!(
        validate_control_snapshot_request_with_probe(true, Some(&probe), Some(Ok(())), full_gpu),
        Ok(())
    );
}

#[test]
fn gpu_opt_in_rejects_not_checkpointable_when_gpu_true() {
    let probe = MockCudaProbe(true);
    let full_gpu = ProtoParts(ProtoParts::FS_AND_MEMORY.0 | ProtoParts::GPU.0);
    let err = validate_control_snapshot_request_with_probe(
        true,
        Some(&probe),
        Some(Err("UVM active".into())),
        full_gpu,
    )
    .expect_err("non-checkpointable GPU state must fail");
    assert_eq!(err.error_code(), error_codes::SNAPSHOT_FAILED);
    assert!(err.message().contains("NotCheckpointable: UVM active"));
}

#[test]
fn gpu_opt_in_allows_image_only_export_even_with_active_cuda() {
    let probe = MockCudaProbe(true);
    assert_eq!(
        validate_control_snapshot_request_with_probe(
            true,
            Some(&probe),
            Some(Err("UVM active".into())),
            ProtoParts::FILESYSTEM,
        ),
        Ok(())
    );
}

#[test]
fn gpu_opt_in_fails_closed_when_gpu_state_torn_down() {
    let err =
        validate_control_snapshot_request_with_probe(true, None, None, ProtoParts::FS_AND_MEMORY)
            .expect_err("missing installed_gpus on GPU sandbox must fail closed");
    assert_eq!(err.error_code(), error_codes::SNAPSHOT_FAILED);
    assert!(err.message().contains("no longer live"));
}

#[test]
fn non_gpu_sandbox_rejects_gpu_part() {
    let full_gpu = ProtoParts(ProtoParts::FS_AND_MEMORY.0 | ProtoParts::GPU.0);
    let err = validate_control_snapshot_request_with_probe(false, None, None, full_gpu)
        .expect_err("non-GPU sandbox must refuse GPU snapshot");
    assert_eq!(err.error_code(), error_codes::SNAPSHOT_FAILED);
    assert!(
        err.message()
            .contains("GPU snapshot requested on a sandbox without GPUs")
    );
}
