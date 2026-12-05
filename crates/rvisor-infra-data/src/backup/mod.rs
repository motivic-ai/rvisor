//! S3 / object-store Raft snapshot backup and point-in-time restore drills.

pub mod drill;
pub mod manifest;
pub mod store;

pub use drill::{
    BackupExportResult, RestoreDrillReport, RestoreDrillSeedStats, VerifiedBackupData,
    export_raft_node_backup, export_service_backup, fetch_and_verify_backup, list_cluster_backups,
    restore_backup_into_service, seed_raft_dir_from_backup, select_point_in_time_backup,
    verify_point_in_time_restore_drill,
};
pub use manifest::{BACKUP_MANIFEST_MAGIC, BACKUP_MANIFEST_VERSION, BackupManifest};
pub use store::{BackupObjectStore, BlobStoreBackupAdapter, S3BackupStore};

#[cfg(test)]
#[path = "backup_test.rs"]
mod tests;
