use std::time::Duration;

use rvisor_protocol::BlobId;

use crate::error::VolumeClientError;
use crate::mount::{SharedVolumeMount, VolumeCommitResult};
use crate::proto::{
    ByteRangeLock, DirEntry, InodeAttr, InodeId, LockKind, LockOwner, LockResult,
    OpenFlags as VolOpenFlags, OpenHandle, VolumeId,
};
use crate::recall::RecallOutcome;
use crate::snapshot::{OpenVolumeInodeDesc, VolumeMountSnapshot};
use crate::transport::{BlobReader, BlobUploader, VolumeTransport};

pub(super) trait VolumeMountOps: Send + Sync {
    fn lookup(&self, parent: InodeId, name: &str) -> Result<InodeAttr, VolumeClientError>;
    fn readdir(&self, dir: InodeId) -> Result<Vec<DirEntry>, VolumeClientError>;
    fn getattr(&self, inode: InodeId) -> Result<InodeAttr, VolumeClientError>;
    fn cached_attr(&self, inode: InodeId) -> Option<InodeAttr>;
    #[allow(clippy::too_many_arguments)]
    fn setattr(
        &self,
        inode: InodeId,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        mtime_unix_ms: Option<u64>,
        atime_unix_ms: Option<u64>,
    ) -> Result<InodeAttr, VolumeClientError>;
    fn create(
        &self,
        parent: InodeId,
        name: &str,
        mode: u32,
        uid: u32,
        gid: u32,
    ) -> Result<InodeAttr, VolumeClientError>;
    fn symlink(
        &self,
        parent: InodeId,
        name: &str,
        target: &[u8],
        mode: u32,
        uid: u32,
        gid: u32,
    ) -> Result<InodeAttr, VolumeClientError>;
    fn mkdir(
        &self,
        parent: InodeId,
        name: &str,
        mode: u32,
        uid: u32,
        gid: u32,
    ) -> Result<InodeAttr, VolumeClientError>;
    fn unlink(&self, parent: InodeId, name: &str, is_dir: bool) -> Result<(), VolumeClientError>;
    fn mark_inode_unlinked(&self, inode: InodeId);
    fn rename(
        &self,
        old_parent: InodeId,
        old_name: &str,
        new_parent: InodeId,
        new_name: &str,
    ) -> Result<InodeAttr, VolumeClientError>;
    fn open(&self, inode: InodeId, flags: VolOpenFlags) -> Result<OpenHandle, VolumeClientError>;
    fn read(
        &self,
        handle: OpenHandle,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>, VolumeClientError>;
    fn write(
        &self,
        handle: OpenHandle,
        offset: u64,
        data: &[u8],
    ) -> Result<usize, VolumeClientError>;
    fn write_append(
        &self,
        handle: OpenHandle,
        vol_ino: InodeId,
        data: &[u8],
    ) -> Result<(usize, u64), VolumeClientError>;
    fn close(&self, handle: OpenHandle) -> Result<(), VolumeClientError>;
    fn fsync_file(&self, inode: InodeId) -> Result<(), VolumeClientError>;
    fn fsync_dir(&self, dir_inode: InodeId) -> Result<u32, VolumeClientError>;
    fn release_idle_leases(&self) -> Result<(), VolumeClientError>;
    fn flush_all_and_release_idle(&self) -> Result<(), VolumeClientError>;
    fn sync_mount(&self) -> Result<u32, VolumeClientError>;
    fn discarded_data_error(&self) -> Option<VolumeClientError>;
    fn take_discarded_data_error(&self) -> Option<VolumeClientError>;
    fn publish_dirty(&self, inode: InodeId) -> Result<u64, VolumeClientError>;
    fn needs_publish(&self, inode: InodeId) -> bool;
    fn is_unpublished_dir_file(&self, inode: InodeId) -> bool;
    fn effective_attr(&self, attr: InodeAttr) -> InodeAttr;
    fn truncate(&self, inode: InodeId, new_size: u64) -> Result<InodeAttr, VolumeClientError>;
    fn poll_and_handle_recalls(
        &self,
        poll_service: bool,
    ) -> Result<Vec<RecallOutcome>, VolumeClientError>;
    fn wait_and_handle_recalls(
        &self,
        timeout: Duration,
    ) -> Result<Vec<RecallOutcome>, VolumeClientError>;
    fn wake_recall_waiter(&self);
    fn export_mount_state(&self) -> VolumeMountSnapshot;
    fn volume_id(&self) -> VolumeId;
    fn is_read_only(&self) -> bool;
    fn snapshot_root(&self) -> Option<BlobId>;
    fn commit(&self) -> Result<VolumeCommitResult, VolumeClientError>;
    fn reload(&self) -> Result<(), VolumeClientError>;
    fn lock(
        &self,
        inode: InodeId,
        owner: LockOwner,
        kind: LockKind,
        start: u64,
        len: u64,
    ) -> Result<LockResult, VolumeClientError>;
    fn unlock(
        &self,
        inode: InodeId,
        owner: LockOwner,
        start: u64,
        len: u64,
    ) -> Result<(), VolumeClientError>;
    fn query_lock(
        &self,
        inode: InodeId,
        owner: LockOwner,
        kind: LockKind,
        start: u64,
        len: u64,
    ) -> Result<Option<ByteRangeLock>, VolumeClientError>;
    fn release_owner_locks(
        &self,
        inode: InodeId,
        owner: LockOwner,
    ) -> Result<(), VolumeClientError>;
    fn prepare_stateless_stop(&self) -> Result<Vec<OpenVolumeInodeDesc>, VolumeClientError>;
    fn reopen_stateless_inodes(
        &self,
        descs: &[OpenVolumeInodeDesc],
    ) -> Result<Vec<Result<OpenHandle, VolumeClientError>>, VolumeClientError>;
}

impl<T, U, R> VolumeMountOps for SharedVolumeMount<T, U, R>
where
    T: VolumeTransport + 'static,
    U: BlobUploader + 'static,
    R: BlobReader + 'static,
{
    fn lookup(&self, parent: InodeId, name: &str) -> Result<InodeAttr, VolumeClientError> {
        SharedVolumeMount::lookup(self, parent, name)
    }

    fn readdir(&self, dir: InodeId) -> Result<Vec<DirEntry>, VolumeClientError> {
        SharedVolumeMount::readdir(self, dir)
    }

    fn getattr(&self, inode: InodeId) -> Result<InodeAttr, VolumeClientError> {
        SharedVolumeMount::getattr(self, inode)
    }

    fn cached_attr(&self, inode: InodeId) -> Option<InodeAttr> {
        SharedVolumeMount::cached_attr(self, inode)
    }

    fn setattr(
        &self,
        inode: InodeId,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        mtime_unix_ms: Option<u64>,
        atime_unix_ms: Option<u64>,
    ) -> Result<InodeAttr, VolumeClientError> {
        SharedVolumeMount::setattr(
            self,
            inode,
            mode,
            uid,
            gid,
            size,
            mtime_unix_ms,
            atime_unix_ms,
        )
    }

    fn create(
        &self,
        parent: InodeId,
        name: &str,
        mode: u32,
        uid: u32,
        gid: u32,
    ) -> Result<InodeAttr, VolumeClientError> {
        SharedVolumeMount::create(self, parent, name, mode, uid, gid)
    }

    fn symlink(
        &self,
        parent: InodeId,
        name: &str,
        target: &[u8],
        mode: u32,
        uid: u32,
        gid: u32,
    ) -> Result<InodeAttr, VolumeClientError> {
        SharedVolumeMount::symlink(self, parent, name, target, mode, uid, gid)
    }
    fn mkdir(
        &self,
        parent: InodeId,
        name: &str,
        mode: u32,
        uid: u32,
        gid: u32,
    ) -> Result<InodeAttr, VolumeClientError> {
        SharedVolumeMount::mkdir(self, parent, name, mode, uid, gid)
    }

    fn unlink(&self, parent: InodeId, name: &str, is_dir: bool) -> Result<(), VolumeClientError> {
        SharedVolumeMount::unlink(self, parent, name, is_dir)
    }

    fn mark_inode_unlinked(&self, inode: InodeId) {
        SharedVolumeMount::mark_inode_unlinked(self, inode)
    }

    fn rename(
        &self,
        old_parent: InodeId,
        old_name: &str,
        new_parent: InodeId,
        new_name: &str,
    ) -> Result<InodeAttr, VolumeClientError> {
        SharedVolumeMount::rename(self, old_parent, old_name, new_parent, new_name)
    }

    fn open(&self, inode: InodeId, flags: VolOpenFlags) -> Result<OpenHandle, VolumeClientError> {
        SharedVolumeMount::open(self, inode, flags)
    }

    fn read(
        &self,
        handle: OpenHandle,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>, VolumeClientError> {
        SharedVolumeMount::read(self, handle, offset, len)
    }

    fn write(
        &self,
        handle: OpenHandle,
        offset: u64,
        data: &[u8],
    ) -> Result<usize, VolumeClientError> {
        SharedVolumeMount::write(self, handle, offset, data)
    }

    fn write_append(
        &self,
        handle: OpenHandle,
        _vol_ino: InodeId,
        data: &[u8],
    ) -> Result<(usize, u64), VolumeClientError> {
        SharedVolumeMount::write_append(self, handle, data)
    }

    fn close(&self, handle: OpenHandle) -> Result<(), VolumeClientError> {
        SharedVolumeMount::close(self, handle)
    }

    fn fsync_file(&self, inode: InodeId) -> Result<(), VolumeClientError> {
        SharedVolumeMount::fsync_file(self, inode)
    }

    fn fsync_dir(&self, dir_inode: InodeId) -> Result<u32, VolumeClientError> {
        SharedVolumeMount::fsync_dir(self, dir_inode)
    }

    fn release_idle_leases(&self) -> Result<(), VolumeClientError> {
        SharedVolumeMount::release_idle_leases(self)
    }

    fn flush_all_and_release_idle(&self) -> Result<(), VolumeClientError> {
        SharedVolumeMount::flush_all_and_release_idle(self)
    }

    fn sync_mount(&self) -> Result<u32, VolumeClientError> {
        SharedVolumeMount::sync_mount(self)
    }

    fn discarded_data_error(&self) -> Option<VolumeClientError> {
        SharedVolumeMount::discarded_data_error(self)
    }

    fn take_discarded_data_error(&self) -> Option<VolumeClientError> {
        SharedVolumeMount::take_discarded_data_error(self)
    }

    fn publish_dirty(&self, inode: InodeId) -> Result<u64, VolumeClientError> {
        SharedVolumeMount::publish_dirty(self, inode)
    }

    fn needs_publish(&self, inode: InodeId) -> bool {
        SharedVolumeMount::needs_publish(self, inode)
    }

    fn is_unpublished_dir_file(&self, inode: InodeId) -> bool {
        SharedVolumeMount::is_unpublished_dir_file(self, inode)
    }

    fn effective_attr(&self, attr: InodeAttr) -> InodeAttr {
        if self.file_lease(attr.inode).is_some() || self.has_unpublished_state(attr.inode) {
            SharedVolumeMount::getattr(self, attr.inode).unwrap_or(attr)
        } else {
            attr
        }
    }

    fn truncate(&self, inode: InodeId, new_size: u64) -> Result<InodeAttr, VolumeClientError> {
        SharedVolumeMount::truncate(self, inode, new_size)
    }

    fn poll_and_handle_recalls(
        &self,
        poll_service: bool,
    ) -> Result<Vec<RecallOutcome>, VolumeClientError> {
        SharedVolumeMount::poll_and_handle_recalls(self, poll_service)
    }

    fn wait_and_handle_recalls(
        &self,
        timeout: Duration,
    ) -> Result<Vec<RecallOutcome>, VolumeClientError> {
        SharedVolumeMount::wait_and_handle_recalls(self, timeout)
    }

    fn wake_recall_waiter(&self) {
        SharedVolumeMount::wake_recall_waiter(self)
    }

    fn export_mount_state(&self) -> VolumeMountSnapshot {
        SharedVolumeMount::export_mount_state(self)
    }

    fn volume_id(&self) -> VolumeId {
        SharedVolumeMount::config(self).volume_id
    }

    fn is_read_only(&self) -> bool {
        SharedVolumeMount::is_read_only(self)
    }

    fn snapshot_root(&self) -> Option<BlobId> {
        SharedVolumeMount::config(self).snapshot_root
    }

    fn commit(&self) -> Result<VolumeCommitResult, VolumeClientError> {
        SharedVolumeMount::commit(self)
    }

    fn reload(&self) -> Result<(), VolumeClientError> {
        SharedVolumeMount::reload(self)
    }

    fn lock(
        &self,
        inode: InodeId,
        owner: LockOwner,
        kind: LockKind,
        start: u64,
        len: u64,
    ) -> Result<LockResult, VolumeClientError> {
        SharedVolumeMount::lock(self, inode, owner, kind, start, len)
    }

    fn unlock(
        &self,
        inode: InodeId,
        owner: LockOwner,
        start: u64,
        len: u64,
    ) -> Result<(), VolumeClientError> {
        SharedVolumeMount::unlock(self, inode, owner, start, len)
    }

    fn query_lock(
        &self,
        inode: InodeId,
        owner: LockOwner,
        kind: LockKind,
        start: u64,
        len: u64,
    ) -> Result<Option<ByteRangeLock>, VolumeClientError> {
        SharedVolumeMount::query_lock(self, inode, owner, kind, start, len)
    }

    fn release_owner_locks(
        &self,
        inode: InodeId,
        owner: LockOwner,
    ) -> Result<(), VolumeClientError> {
        SharedVolumeMount::release_owner_locks(self, inode, owner)
    }

    fn prepare_stateless_stop(&self) -> Result<Vec<OpenVolumeInodeDesc>, VolumeClientError> {
        SharedVolumeMount::prepare_stateless_stop(self)
    }

    fn reopen_stateless_inodes(
        &self,
        descs: &[OpenVolumeInodeDesc],
    ) -> Result<Vec<Result<OpenHandle, VolumeClientError>>, VolumeClientError> {
        SharedVolumeMount::reopen_stateless_inodes(self, descs)
    }
}
