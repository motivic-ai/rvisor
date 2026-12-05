#![forbid(unsafe_code)]

//! Cloud-bucket mounting (`rvisor-warden-volume::BucketFs`) wired over the sandbox's
//! worker pager session (`WardenPagerBlobStore`).
//!
//! Credentials never enter the warden: every mount is identified solely by its worker-issued
//! `grant_id` and guest-visible configuration ([`WardenBucketMountSpec`]).

pub mod backend;

#[cfg(test)]
mod tests;

use std::sync::Arc;

use rvisor_blob::VolumeMountSpec;
use rvisor_kernel_core::kind::FsContext;
use rvisor_kernel_fs::{MountFlags, Vfs};
use rvisor_kernel_table::{Handle, RegisteredThread};
use rvisor_warden_volume::{
    BucketBackend, BucketFs, BucketFsConfig, BucketFsHandle, BucketFsRegistry, BucketMountSnapshot,
};

use crate::error::WardenError;
use crate::pager_session::WardenPagerBlobStore;
use crate::volume::{
    prepare_mountpoint_no_symlinks, validate_volume_mount_path, volume_mount_paths_overlap,
};

pub use self::backend::PagerBucketBackend;

/// Credential-free warden-side specification for mounting a worker-authorized cloud bucket.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WardenBucketMountSpec {
    /// Worker-issued grant handle registered with `PagerDaemon`.
    pub grant_id: u32,
    /// Normalized absolute guest mount path (e.g. `"/data"`).
    pub path: String,
    /// Bucket object key prefix matching the grant's authorized prefix (e.g. `"datasets/"`).
    pub prefix: String,
    /// When `true` (V1 default), the mount is read-only (`EROFS` on writes/mutations).
    pub read_only: bool,
    /// Optional byte cap per locally staged V2 write handle.
    pub max_object_bytes: Option<u64>,
}

/// Validate a set of cloud-bucket mount specs against each other and against any shared volume
/// mounts configured on the same sandbox.
pub fn validate_bucket_mount_specs(
    buckets: &[WardenBucketMountSpec],
    volumes: &[VolumeMountSpec],
) -> Result<(), String> {
    for (i, spec) in buckets.iter().enumerate() {
        validate_volume_mount_path(&spec.path)?;
        if spec.max_object_bytes == Some(0) {
            return Err(format!(
                "bucket mount {:?} max_object_bytes must be greater than 0",
                spec.path
            ));
        }
        for prev in &buckets[..i] {
            if prev.path == spec.path {
                return Err(format!("duplicate bucket guest path {:?}", spec.path));
            }
            if volume_mount_paths_overlap(&prev.path, &spec.path) {
                return Err(format!(
                    "overlapping bucket guest paths {:?} and {:?}",
                    prev.path, spec.path
                ));
            }
        }
        for vol in volumes {
            if vol.path == spec.path {
                return Err(format!(
                    "bucket guest path {:?} conflicts with volume guest path {:?}",
                    spec.path, vol.path
                ));
            }
            if volume_mount_paths_overlap(&vol.path, &spec.path) {
                return Err(format!(
                    "bucket guest path {:?} overlaps volume guest path {:?}",
                    spec.path, vol.path
                ));
            }
        }
    }
    Ok(())
}

struct MountedBucket {
    grant_id: u32,
    path: String,
    handle: BucketFsHandle,
}

/// Per-sandbox mounted cloud buckets and their private [`BucketFsRegistry`].
pub(crate) struct MountedBuckets {
    _registry: Arc<BucketFsRegistry>,
    mounts: Vec<MountedBucket>,
}

impl MountedBuckets {
    /// Validate and mount every [`WardenBucketMountSpec`] onto `vfs` over `pager`.
    ///
    /// Rolls back any already-mounted buckets cleanly if a later mount fails.
    pub(crate) fn mount_all(
        vfs: &Arc<Vfs>,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        specs: &[WardenBucketMountSpec],
        volume_mounts: &[VolumeMountSpec],
        pager: Arc<WardenPagerBlobStore>,
    ) -> Result<Self, WardenError> {
        validate_bucket_mount_specs(specs, volume_mounts).map_err(WardenError::Volume)?;

        let registry = BucketFsRegistry::new();
        let backend: Arc<dyn BucketBackend> = Arc::new(PagerBucketBackend::new(pager));
        let mut mounts: Vec<MountedBucket> = Vec::with_capacity(specs.len());

        for spec in specs {
            if let Err(err) = prepare_mountpoint_no_symlinks(vfs, thread, fs_ctx, &spec.path) {
                Self::rollback_mounts(vfs, thread, fs_ctx, &mut mounts);
                return Err(err);
            }

            let cfg = if spec.read_only {
                BucketFsConfig::read_only(spec.grant_id, &spec.prefix)
            } else {
                BucketFsConfig::read_write(spec.grant_id, &spec.prefix)
            }
            .with_max_staging_bytes(spec.max_object_bytes);

            let flags = if spec.read_only {
                MountFlags::RDONLY
            } else {
                MountFlags::EMPTY
            };

            let handle = match BucketFs::mount_with_registry(
                vfs,
                thread,
                fs_ctx,
                spec.path.as_bytes(),
                Arc::clone(&backend),
                cfg,
                flags,
                Arc::clone(&registry),
            ) {
                Ok(h) => h,
                Err(errno) => {
                    Self::rollback_mounts(vfs, thread, fs_ctx, &mut mounts);
                    return Err(WardenError::Volume(format!(
                        "bucket grant {} ({}): VFS mount failed: {errno:?}",
                        spec.grant_id, spec.path
                    )));
                }
            };

            mounts.push(MountedBucket {
                grant_id: spec.grant_id,
                path: spec.path.clone(),
                handle,
            });
        }

        Ok(Self {
            _registry: registry,
            mounts,
        })
    }

    fn rollback_mounts(
        vfs: &Vfs,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        mounts: &mut Vec<MountedBucket>,
    ) {
        for mounted in mounts.drain(..).rev() {
            let _ = mounted.handle.unmount(vfs, thread, fs_ctx);
        }
    }

    /// Unmount every mounted cloud bucket in reverse order.
    ///
    /// Uses a fresh root `FsContext` so a guest `chdir` inside a bucket mount cannot cause
    /// `EBUSY`.
    pub(crate) fn unmount_all(&mut self, vfs: &Vfs, thread: &RegisteredThread) {
        if self.mounts.is_empty() {
            return;
        }
        match vfs.create_root_fs_context(thread, 0) {
            Ok(root_ctx) => {
                for mounted in self.mounts.drain(..).rev() {
                    if let Err(errno) = mounted.handle.unmount(vfs, thread, root_ctx) {
                        eprintln!(
                            "rvisor-warden: unmount cloud bucket grant {} ({}) failed: {errno:?}",
                            mounted.grant_id, mounted.path
                        );
                    }
                }
                vfs.unpin_fs_context(thread, root_ctx);
            }
            Err(errno) => {
                eprintln!(
                    "rvisor-warden: failed to create root fs context for bucket unmount: {errno:?}"
                );
                self.mounts.clear();
            }
        }
    }

    /// Export credential-free snapshot descriptors for every mounted cloud bucket.
    #[allow(dead_code)]
    pub(crate) fn export_snapshots(&self) -> Vec<BucketMountSnapshot> {
        self.mounts
            .iter()
            .map(|m| m.handle.snapshot_descriptor())
            .collect()
    }
}
