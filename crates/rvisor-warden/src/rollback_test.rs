use rvisor_blob::{BlobId, LocalDirStore};
use rvisor_protocol::{HostArch, JobId, PlacementEpoch};
use rvisor_warden_control::{RollbackRequest, WARDEN_BINARY_VERSION};
use rvisor_warden_snapshot::{SavedClocks, SnapshotManifest, SnapshotMode, SnapshotParts};

use crate::cli::ControlSocketArgs;
use crate::error::WardenError;
use crate::runtime::PlatformBackend;

use super::prepare_in_place_rollback;

fn dummy_args(blob_dir: std::path::PathBuf) -> ControlSocketArgs {
    let dir = blob_dir.parent().unwrap().to_path_buf();
    ControlSocketArgs {
        control_socket: dir.join("control.sock"),
        exit_journal: dir.join("exit.journal"),
        blob_dir,
        export_blob_dir: None,
        export_root: None,
        export_root_from_job_dir: false,
        nic_socket: None,
        data_socket: None,
        data_worker_socket: None,
        data_namespace: None,
        guest_cgroup: None,
        pager_socket: None,
        volumes: Vec::new(),
        buckets: Vec::new(),
        gpus: None,
        gpu_resume_stall_ms: 180_000,
        platform: PlatformBackend::Auto,
        net_policy_enforced: false,
    }
}

#[test]
fn prepare_rollback_rejects_stale_epoch_before_store_access() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let args = dummy_args(tmp.path().join("blobs"));
    let req = RollbackRequest {
        epoch: PlacementEpoch(99),
        manifest: BlobId::ZERO,
    };
    let err = prepare_in_place_rollback(
        &args,
        JobId::new(1, 1),
        PlacementEpoch(1),
        req,
        WARDEN_BINARY_VERSION as u32,
    )
    .err()
    .expect("stale epoch must be rejected");
    assert!(err.to_string().contains("stale placement epoch"));
}

#[test]
fn prepare_rollback_rejects_missing_manifest_blob() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let blob_dir = tmp.path().join("blobs");
    std::fs::create_dir_all(&blob_dir).unwrap();
    let _ = LocalDirStore::open(&blob_dir).unwrap();
    let args = dummy_args(blob_dir);
    let req = RollbackRequest {
        epoch: PlacementEpoch(1),
        manifest: BlobId::ZERO,
    };
    let err = prepare_in_place_rollback(
        &args,
        JobId::new(1, 1),
        PlacementEpoch(1),
        req,
        WARDEN_BINARY_VERSION as u32,
    )
    .err()
    .expect("missing manifest must fail");
    assert!(matches!(
        err,
        WardenError::Snapshot(_) | WardenError::Blob(_)
    ));
}

#[test]
fn prepare_rollback_rejects_filesystem_only_manifest() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let blob_dir = tmp.path().join("blobs");
    let store = LocalDirStore::open(&blob_dir).unwrap();
    let manifest = SnapshotManifest {
        format_version: 3,
        schema_epoch: 1,
        min_build: WARDEN_BINARY_VERSION as u32,
        arch: if cfg!(target_arch = "aarch64") {
            HostArch::Arm64
        } else {
            HostArch::X86_64
        },
        job_id: JobId::new(1, 7),
        parts: SnapshotParts::FILESYSTEM,
        mode: SnapshotMode::Full,
        durable: true,
        family_id: 1,
        parent_manifest: None,
        sandbox_epoch: 1,
        saved_clocks: SavedClocks::default(),
        table_entries: Vec::new(),
        memory_tree_root: None,
        memory_spaces: Vec::new(),
        file_contents: Vec::new(),
        fs_roots: Vec::new(),
        gpu_meta: None,
        transient_secrets: None,
        live_tasks: Vec::new(),
        guest_cpu: None,
        guestfs_state: None,
        volume_mounts: Vec::new(),
    };
    let (id, _) = manifest.commit(&store).expect("commit manifest");

    let args = dummy_args(blob_dir);
    let req = RollbackRequest {
        epoch: PlacementEpoch(2),
        manifest: id,
    };
    let err = prepare_in_place_rollback(
        &args,
        JobId::new(1, 7),
        PlacementEpoch(2),
        req,
        WARDEN_BINARY_VERSION as u32,
    )
    .err()
    .expect("FS-only manifest must be refused for live rollback");
    assert!(err.to_string().contains("SnapshotParts::MEMORY"));
}
