use std::collections::{HashMap, HashSet};
use std::sync::{Arc, MutexGuard, Weak};

use rvisor_kernel_core::kind::{AddressSpace, FileContent, FileDescription, FsContext, Mount};
use rvisor_kernel_fs::{
    ExtentFs, FD_CLOEXEC, FdTable, FileKind, FsContextState, OpenFlags, ProcProcessProvider,
    S_IFDIR, S_IFLNK, S_IFMT, S_IFREG, TmpFs, Vfs, VfsSnapshot,
};
use rvisor_kernel_mm::MappingKind;
use rvisor_kernel_table::{Handle, RegisteredThread};
use rvisor_kernel_task::TaskTables;
use rvisor_warden_guestfs::{GuestFs, GuestFsOpenFd};
use rvisor_warden_snapshot::{SnapshotError, SnapshotParts, VolumeMountManifestEntry};

use crate::rootfs::RvimExtentImageSource;
use crate::tty::TtySnapshotQuiesce;
use crate::volume::{MountedVolumesInner, RecallPauseGuard};

use super::wire::{
    CapturedVfsBlobs, ConsoleFdSnapshot, ConsoleTtyState, ProcMetaSnapshot, SavedConsoleFd,
    SavedProcMeta, SavedVmaOrigin,
};
use super::{CONSOLE_KIND, fd_state, tmpfs_usage};

/// Live snapshot guard & VFS/guestfs/proc capture handle.
///
/// Mutable `TmpFs` mounts (`/`, `/tmp`, `/dev/shm`), `FsContext`s (`cwd`, `root`,
/// `umask`, controlling terminal), and open regular/pipe/eventfd/epoll/chardev/PTY FDs
/// are captured into `RVFS0001` (`manifest.fs_roots`), console state into
/// `console_fds_v2`, `/proc/<tgid>` metadata into `proc_meta_v2`, and `/run/rvisor/*`
/// FDs/state into `SnapshotManifest::guestfs_state`.
///
/// Still fails closed cleanly on genuinely uncaptured state:
/// - an image root without a durable RVIM source
/// - `mmap`-promoted `TmpFs` files (`mem_store().ever_paged()`)
/// - held advisory file locks (POSIX, OFD, or `flock`)
/// - unsupported open FDs (sockets, GPU device FDs, `/proc`/`/sys` FDs, etc.),
///   caught fail-closed by `VfsSnapshot::capture_filtered`.
#[derive(Clone)]
pub struct FsSnapshotGuard {
    pub(super) tty: bool,
    pub(super) tty_pty_id: Option<u64>,
    pub(super) tty_quiesce: Option<TtySnapshotQuiesce>,
    pub(super) has_volumes: bool,
    pub(super) has_buckets: bool,
    pub(super) volumes: Option<Weak<MountedVolumesInner>>,
    pub(super) root_is_tmpfs: bool,
    pub(super) image: Option<(Weak<ExtentFs>, Arc<RvimExtentImageSource>)>,
    pub(super) vfs: Weak<Vfs>,
    pub(super) fs_ctx: Handle<FsContext>,
    pub(super) base_ctx: Option<FsContextState>,
    pub(crate) kernel: Weak<rvisor_kernel_sys::Kernel>,
    pub(super) fds: Weak<FdTable>,
    pub(super) base_fds: Vec<(u32, Handle<FileDescription>, u32)>,
    pub(super) guestfs_mount: Handle<Mount>,
    pub(super) guestfs: Weak<GuestFs>,
    pub(super) tmpfs: Vec<(Weak<TmpFs>, (u64, u64))>,
    pub(super) scaffold: &'static [&'static [u8]],
}

impl FsSnapshotGuard {
    fn init_fds(&self, vfs: &Vfs, thread: &RegisteredThread) -> Option<Arc<FdTable>> {
        let tasks = vfs.tasks();
        if let Some(kernel) = self.kernel.upgrade() {
            let init = tasks.init_thread_group();
            let leader = tasks.thread_group_meta(thread, init)?.leader;
            return kernel.task_fd_table(leader).or_else(|| {
                tasks
                    .thread_group_tasks(init)?
                    .into_iter()
                    .find_map(|t| kernel.task_fd_table(t))
            });
        }
        tasks
            .thread_group_meta(thread, tasks.init_thread_group())
            .and_then(|meta| vfs.proc_files(meta.tgid))
            .or_else(|| self.fds.upgrade())
    }

    /// Return `true` when this sandbox has mounted shared volumes (static for its lifetime).
    pub(crate) const fn has_volumes(&self) -> bool {
        self.has_volumes
    }

    /// Return `true` when this sandbox's root `/` is backed by an `RVIM` image (`ExtentFs`).
    pub(crate) const fn has_image_root(&self) -> bool {
        self.image.is_some()
    }

    /// Compute a host-side `O(dirty_inodes)` [`rvisor_warden_guestfs::FsDiff`] while guest
    /// tasks are stopped under STW. Fails closed on non-image (`TmpFs`) roots.
    pub(crate) fn compute_fs_diff(
        &self,
        thread: &RegisteredThread,
        opts: &rvisor_warden_guestfs::FsDiffOptions,
    ) -> Result<rvisor_warden_guestfs::FsDiff, crate::error::WardenError> {
        let Some((fs, base)) = &self.image else {
            return Err(crate::error::WardenError::Snapshot(
                SnapshotError::InvalidArgument(
                    "fs_diff requires an RVIM image-backed root filesystem (unsupported on bare TmpFs roots)"
                        .into(),
                ),
            ));
        };
        let fs = fs
            .upgrade()
            .ok_or(crate::error::WardenError::SandboxExited)?;
        rvisor_warden_guestfs::compute_extent_fs_diff(
            &fs,
            thread,
            base.as_ref(),
            self.scaffold,
            opts,
        )
        .map_err(|errno| crate::error::WardenError::Fs {
            context: "compute ExtentFs overlay diff".into(),
            errno,
        })
    }

    /// Export a portable `RVIM` rootfs image while guest tasks are stopped under STW.
    /// Fails closed on non-image (`TmpFs`) roots.
    pub(crate) fn export_portable_image(
        &self,
        thread: &RegisteredThread,
        store: &Arc<dyn rvisor_blob::BlobStore>,
    ) -> Result<crate::rootfs::ExportedImage, crate::error::WardenError> {
        let Some((fs, base)) = &self.image else {
            return Err(crate::error::WardenError::Snapshot(
                SnapshotError::InvalidArgument(
                    "image export requires an RVIM image-backed root filesystem (unsupported on bare TmpFs roots)"
                        .into(),
                ),
            ));
        };
        let fs = fs
            .upgrade()
            .ok_or(crate::error::WardenError::SandboxExited)?;
        crate::rootfs::export_portable_image_root(&fs, thread, base, store, self.scaffold)
    }

    #[cfg(test)]
    pub(crate) fn detached_with_volumes() -> Self {
        let mut guard = Self::detached();
        guard.has_volumes = true;
        guard
    }

    /// Export the image overlay while guest tasks are stopped. The returned index
    /// directly references unchanged data in the base image.
    pub(crate) fn export_image(
        &self,
        thread: &RegisteredThread,
        store: &Arc<dyn rvisor_blob::BlobStore>,
    ) -> Result<Option<(rvisor_blob::BlobId, rvisor_warden_snapshot::ImageFileInodes)>, SnapshotError>
    {
        let Some((fs, base)) = &self.image else {
            return Ok(None);
        };
        let fs = fs
            .upgrade()
            .ok_or_else(|| SnapshotError::InvalidArgument("image filesystem is gone".into()))?;
        crate::rootfs::checkpoint_image_root(&fs, thread, base, store, self.scaffold)
            .map(Some)
            .map_err(|err| SnapshotError::InvalidArgument(format!("export image root: {err}")))
    }

    /// Pause the per-sandbox volume recall driver before quiescing volumes under STW.
    pub(crate) fn pause_volume_recalls(&self) -> Result<Option<RecallPauseGuard>, SnapshotError> {
        if !self.has_volumes {
            return Ok(None);
        }
        let vols = self
            .volumes
            .as_ref()
            .and_then(Weak::upgrade)
            .ok_or_else(|| {
                SnapshotError::InvalidArgument(
                    "live snapshot refused: the sandbox has mounted shared volumes".into(),
                )
            })?;
        vols.pause_recalls().map(Some).ok_or_else(|| {
            SnapshotError::InvalidArgument(
                "live snapshot refused: volume recalls did not pause in time".into(),
            )
        })
    }

    /// Under STW with recalls paused, refuse if any live task holds a lock, mapping, open FD,
    /// cwd, or root on a volume mount; otherwise publish dirty state, release all idle leases,
    /// verify clean mount state, and return the manifest's volume-mounts entries.
    pub(crate) fn check_and_quiesce_volumes(
        &self,
        fs_contexts: &[(u32, Handle<FsContext>)],
        fd_tables: &[(u32, &FdTable)],
        mapped_file_contents: &[Handle<FileContent>],
    ) -> Result<Vec<VolumeMountManifestEntry>, SnapshotError> {
        if !self.has_volumes {
            return Ok(Vec::new());
        }
        let vols = self
            .volumes
            .as_ref()
            .and_then(Weak::upgrade)
            .ok_or_else(|| {
                SnapshotError::InvalidArgument(
                    "live snapshot refused: the sandbox has mounted shared volumes".into(),
                )
            })?;
        let vfs = self.vfs.upgrade().ok_or_else(|| {
            SnapshotError::InvalidArgument(
                "live snapshot refused: the sandbox filesystem is gone".into(),
            )
        })?;
        let thread = vfs.quiescence().register();
        let mounts = vols.mounts();

        // 1. Advisory locks on a volume mount (checked before open FDs so a held lock names the lock).
        for vol in mounts {
            if vfs.locks().any_in_space(vol.fs_id) {
                return Err(SnapshotError::InvalidArgument(format!(
                    "live snapshot refused: advisory lock held on volume mount {}",
                    vol.path
                )));
            }
        }

        // 2. Memory mappings of any volume file across all live address spaces.
        if !mapped_file_contents.is_empty() {
            let mapped_set: HashSet<Handle<FileContent>> =
                mapped_file_contents.iter().copied().collect();
            for vol in mounts {
                for fc in vol.volume_fs.filesystem().live_file_contents(&thread) {
                    if mapped_set.contains(&fc) {
                        return Err(SnapshotError::InvalidArgument(format!(
                            "live snapshot refused: memory mapping held on volume mount {}",
                            vol.path
                        )));
                    }
                }
            }
        }

        let by_mount: HashMap<Handle<Mount>, &crate::volume::MountedVolumeInfo> =
            mounts.iter().map(|m| (m.mount_handle, m)).collect();

        // 3. Open file descriptions of any kind across every live task's FD table.
        let init_fd_arc = self.init_fds(&vfs, &thread);
        let mut fallback_tables: Vec<(u32, &FdTable)> = Vec::new();
        let tables: &[(u32, &FdTable)] = if fd_tables.is_empty() {
            if let Some(ref ft) = init_fd_arc {
                fallback_tables.push((1, ft.as_ref()));
            }
            &fallback_tables
        } else {
            fd_tables
        };
        let pin = thread.pin();
        for &(_table_id, ft) in tables {
            for (fd, file, _fd_flags) in fd_state(ft) {
                let Some(meta) = vfs.file_table().meta_lockfree(&pin, file) else {
                    continue;
                };
                let Some(vol) = by_mount.get(&meta.mount) else {
                    continue;
                };
                let status_flags = vfs
                    .file_table()
                    .status_flags(&pin, file)
                    .unwrap_or(OpenFlags::RDONLY);
                let kind_desc = if status_flags.contains(OpenFlags::PATH) {
                    "open O_PATH file description"
                } else if meta.inode.is_valid() {
                    match vol
                        .volume_fs
                        .filesystem()
                        .stat_inode(meta.inode)
                        .map(|s| s.mode & S_IFMT)
                    {
                        Ok(S_IFDIR) => "open directory",
                        Ok(S_IFLNK) => "open symlink",
                        Ok(S_IFREG) => "open regular file",
                        _ => "open file",
                    }
                } else {
                    "open file"
                };
                return Err(SnapshotError::InvalidArgument(format!(
                    "live snapshot refused: {kind_desc} (fd {fd}) on volume mount {}",
                    vol.path
                )));
            }
        }

        // 4. Current working directory or root directory across every live task's FsContext.
        let mut fallback_ctxs = Vec::new();
        let ctxs: &[(u32, Handle<FsContext>)] = if fs_contexts.is_empty() && self.fs_ctx.is_valid()
        {
            fallback_ctxs.push((1, self.fs_ctx));
            &fallback_ctxs
        } else {
            fs_contexts
        };
        for &(_ctx_id, ctx) in ctxs {
            let Ok(snap) = vfs.fs_contexts().snapshot(ctx) else {
                continue;
            };
            if let Some(vol) = by_mount.get(&snap.cwd_mount) {
                return Err(SnapshotError::InvalidArgument(format!(
                    "live snapshot refused: current working directory on volume mount {}",
                    vol.path
                )));
            }
            if let Some(vol) = by_mount.get(&snap.root_mount) {
                return Err(SnapshotError::InvalidArgument(format!(
                    "live snapshot refused: root directory on volume mount {}",
                    vol.path
                )));
            }
        }

        // 5. Publish everything, release all idle leases, and verify clean state.
        vols.publish_and_release_clean()
            .map_err(SnapshotError::InvalidArgument)
    }

    /// Call with the guest stopped, checking memory-only snapshot invariants
    /// (no uncaptured open FD, `FsContext`, `TmpFs`, or advisory lock changes).
    pub fn check(&self) -> Result<(), SnapshotError> {
        match self.uncaptured_state(false, false) {
            None => Ok(()),
            Some(why) => Err(SnapshotError::InvalidArgument(format!(
                "live snapshot refused: {why}; snapshots do not capture files, fds or sockets yet"
            ))),
        }
    }

    /// Call with the guest stopped, applying snapshot-parts-aware rules:
    ///
    /// - When `parts` includes [`SnapshotParts::FILESYSTEM`], mutable `TmpFs` trees,
    ///   `FsContext` state (`cwd`/`root`/`umask`/ctty), PTYs (including `--tty`), and
    ///   supported open FDs are captured into `RVFS0001` (`VfsSnapshot`), so only
    ///   genuinely uncaptured state (an image root without a durable source,
    ///   `mmap`-promoted `TmpFs`, held advisory file locks) is rejected here and
    ///   unsupported FDs fail closed during `VfsSnapshot::capture_filtered`.
    /// - When `parts` does not include [`SnapshotParts::FILESYSTEM`], `--tty`, open FDs,
    ///   `FsContext`, and `TmpFs` remain strictly checked against the boot baseline,
    ///   exempting only `/run/rvisor`. Open GPU device nodes are refused whatever
    ///   `parts` holds.
    pub fn check_for_parts(&self, parts: SnapshotParts) -> Result<(), SnapshotError> {
        let allow_fs_capture = parts.contains(SnapshotParts::FILESYSTEM);
        match self.uncaptured_state(allow_fs_capture, false) {
            None => Ok(()),
            Some(why) => Err(SnapshotError::InvalidArgument(format!(
                "live snapshot refused: {why}"
            ))),
        }
    }

    /// Like [`Self::check_for_parts`], after mounted volumes have already been checked and quiesced.
    pub(crate) fn check_for_parts_allow_quiesced_volumes(
        &self,
        parts: SnapshotParts,
    ) -> Result<(), SnapshotError> {
        let allow_fs_capture = parts.contains(SnapshotParts::FILESYSTEM);
        match self.uncaptured_state(allow_fs_capture, true) {
            None => Ok(()),
            Some(why) => Err(SnapshotError::InvalidArgument(format!(
                "live snapshot refused: {why}"
            ))),
        }
    }

    /// Acquire the console pump's `io_lock` once under STW and apply any queued
    /// resize before task (`RVPT0002`) and VFS (`RVFS0001`) capture so the pump
    /// cannot mutate PTY state or queue signals between the two captures.
    pub(crate) fn quiesce_tty_for_snapshot(
        &self,
        thread: &RegisteredThread,
    ) -> Option<MutexGuard<'_, ()>> {
        let quiesce = self.tty_quiesce.as_ref()?;
        let vfs = self.vfs.upgrade();
        Some(quiesce.lock_and_flush_resize(vfs.as_deref(), thread))
    }

    /// Capture `RVFS0001` (`VfsSnapshot`), `console_fds_v2`, and `proc_meta_v2` while
    /// the guest is stopped under STW (with `quiesce_tty_for_snapshot` already held).
    /// Fails closed if any open FD is of an unsupported kind (sockets, GPU device FDs,
    /// etc.).
    pub(crate) fn capture_vfs_and_proc_state(
        &self,
        fs_contexts: &[(u32, Handle<FsContext>)],
        fd_tables: &[(u32, &FdTable)],
        live_tgids: &[(u32, Handle<AddressSpace>)],
    ) -> Result<Option<CapturedVfsBlobs>, SnapshotError> {
        let Some(vfs) = self.vfs.upgrade() else {
            return Ok(None);
        };
        let thread = vfs.quiescence().register();

        // Fallback to init fs_ctx / fd_table if caller passed empty slices.
        let mut fallback_ctxs = Vec::new();
        let ctxs: &[(u32, Handle<FsContext>)] = if fs_contexts.is_empty() && self.fs_ctx.is_valid()
        {
            fallback_ctxs.push((1, self.fs_ctx));
            &fallback_ctxs
        } else {
            fs_contexts
        };
        let init_fd_arc = self.init_fds(&vfs, &thread);
        let mut fallback_tables: Vec<(u32, &FdTable)> = Vec::new();
        let tables: &[(u32, &FdTable)] = if fd_tables.is_empty() {
            if let Some(ref ft) = init_fd_arc {
                fallback_tables.push((1, ft.as_ref()));
            }
            &fallback_tables
        } else {
            fd_tables
        };

        let mut console_entries: Vec<SavedConsoleFd> = Vec::new();
        let mut console_desc_ids: HashMap<Handle<FileDescription>, u32> = HashMap::new();
        let mut next_console_desc_id: u32 = 1;
        let guestfs_mount = self.guestfs_mount;

        // Caller holds `quiesce_tty_for_snapshot` across both task and VFS capture.
        let mut external_master_ptys = Vec::new();
        let console_tty = if self.tty {
            match self.tty_pty_id.and_then(|id| {
                vfs.pty_registry()
                    .pty_console_state(id)
                    .filter(|&(_, master_open)| master_open)
                    .map(|_| id)
            }) {
                Some(id) => {
                    external_master_ptys.push(id);
                    ConsoleTtyState::Live(id)
                }
                None => ConsoleTtyState::Closed,
            }
        } else {
            ConsoleTtyState::None
        };

        let vfs_snap = VfsSnapshot::capture_with_options(
            &vfs,
            &thread,
            ctxs,
            tables,
            self.image.is_some(),
            &external_master_ptys,
            |table_id, fd, fh| {
                let pin = thread.pin();
                let Some(meta) = vfs.file_table().meta_lockfree(&pin, fh) else {
                    return false;
                };
                if guestfs_mount.is_valid() && meta.mount == guestfs_mount {
                    // Handled by `capture_guestfs_state` into `manifest.guestfs_state`.
                    return true;
                }
                if meta.kind == CONSOLE_KIND.0 {
                    let status_flags = vfs
                        .file_table()
                        .status_flags(&pin, fh)
                        .unwrap_or(OpenFlags::RDONLY)
                        .bits();
                    let cloexec = tables
                        .iter()
                        .find(|&&(tid, _)| tid == table_id)
                        .and_then(|&(_, ft)| ft.get_fd_flags(fd).ok())
                        .is_some_and(|fl| (fl & FD_CLOEXEC) != 0);
                    let desc_id = *console_desc_ids.entry(fh).or_insert_with(|| {
                        let id = next_console_desc_id;
                        next_console_desc_id += 1;
                        id
                    });
                    console_entries.push(SavedConsoleFd {
                        table_id,
                        fd,
                        desc_id,
                        stream: meta.backend_id,
                        status_flags,
                        cloexec,
                    });
                    return true;
                }
                false
            },
        )
        .map_err(|err| SnapshotError::InvalidArgument(format!("live snapshot refused: {err}")))?;

        let proc_mem = vfs.proc_memory();
        let mut proc_entries = Vec::with_capacity(live_tgids.len());
        let mut sorted_tgids = live_tgids.to_vec();
        sorted_tgids.sort_unstable_by_key(|&(tgid, _)| tgid);
        sorted_tgids.dedup_by_key(|(tgid, _)| *tgid);
        for (tgid, space) in sorted_tgids {
            let mut vmas = Vec::new();
            if space.is_valid()
                && let Some(ref mem) = proc_mem
            {
                for named in mem.named_vmas(space) {
                    if let Some(orig) = named.origin.as_deref() {
                        let live_path = (orig.mount.is_valid() && orig.dentry.is_valid())
                            .then(|| {
                                vfs.mounts()
                                    .resolve_dentry_path(&thread, orig.mount, orig.dentry)
                            })
                            .flatten()
                            .unwrap_or_else(|| orig.path.to_string());
                        let deleted = orig.deleted
                            || (orig.mount.is_valid()
                                && orig.dentry.is_valid()
                                && vfs.is_dentry_unlinked(
                                    &thread,
                                    orig.mount,
                                    orig.dentry,
                                    &live_path,
                                    orig.dev,
                                    orig.ino,
                                ));
                        vmas.push(SavedVmaOrigin {
                            start: named.vma.start,
                            end: named.vma.end,
                            file_offset: named.vma.file_offset.saturating_add(orig.offset_bias),
                            dev: orig.dev,
                            ino: orig.ino,
                            path: live_path,
                            deleted,
                        });
                    } else if named.vma.kind == MappingKind::Brk {
                        vmas.push(SavedVmaOrigin {
                            start: named.vma.start,
                            end: named.vma.end,
                            file_offset: 0,
                            dev: 0,
                            ino: 0,
                            path: "[heap]".to_string(),
                            deleted: false,
                        });
                    }
                }
            }
            if let Some(info) = vfs.proc_processes().process_info(tgid) {
                proc_entries.push(SavedProcMeta {
                    tgid,
                    comm: info.comm,
                    cmdline: info.cmdline,
                    exe: info.exe,
                    auxv: info.auxv,
                    vmas,
                });
            } else if !vmas.is_empty() {
                proc_entries.push(SavedProcMeta {
                    tgid,
                    vmas,
                    ..SavedProcMeta::default()
                });
            }
        }

        Ok(Some(CapturedVfsBlobs {
            rvfs_bytes: vfs_snap.encode(),
            console_fds_bytes: ConsoleFdSnapshot {
                console_tty,
                entries: console_entries,
            }
            .encode(),
            proc_meta_bytes: ProcMetaSnapshot {
                entries: proc_entries,
            }
            .encode(),
        }))
    }

    /// Capture open `/run/rvisor/*` FDs, `/run/rvisor/signal` registrations, active
    /// `/run/rvisor/hold` records, and `/run/rvisor/{snapshot,fork}` transaction state
    /// while the guest is stopped under STW (Issue #659).
    ///
    /// Returns `Ok(None)` if the guestfs has no non-default state or open FDs to carry.
    pub fn capture_guestfs_state(
        &self,
        tasks: &TaskTables,
    ) -> Result<Option<Vec<u8>>, SnapshotError> {
        let (Some(vfs), Some(guestfs)) = (self.vfs.upgrade(), self.guestfs.upgrade()) else {
            return Ok(None);
        };
        if !self.guestfs_mount.is_valid() {
            return Ok(None);
        }

        let thread = vfs.quiescence().register();
        let Some(fds) = self.init_fds(&vfs, &thread) else {
            return Ok(None);
        };
        let guestfs_fs = guestfs.filesystem();
        let mut open_fds = Vec::new();
        let mut desc_ids: HashMap<Handle<FileDescription>, u64> = HashMap::new();
        let mut next_desc_id: u64 = 1;

        for (fd, file, fd_flags) in fd_state(&fds) {
            let (dentry, attr_open_id, open_flags, offset) = {
                let pin = thread.pin();
                let Some(meta) = vfs.file_table().meta_lockfree(&pin, file) else {
                    continue;
                };
                if meta.mount != self.guestfs_mount {
                    continue;
                }
                let flags = vfs
                    .file_table()
                    .status_flags(&pin, file)
                    .unwrap_or(OpenFlags::RDONLY);
                let open_flags = flags.bits();
                let offset = vfs.file_table().offset(&pin, file).unwrap_or(0);
                let attr_open_id = (meta.kind == FileKind::ATTR.0
                    && !flags.contains(OpenFlags::PATH))
                .then_some(meta.backend_id);
                (meta.dentry, attr_open_id, open_flags, offset)
            };

            let mut comps =
                guestfs_fs
                    .dentry_path_components(&thread, dentry)
                    .map_err(|errno| {
                        SnapshotError::InvalidArgument(format!(
                            "failed to resolve /run/rvisor path for fd {fd}: {errno:?}"
                        ))
                    })?;
            comps.reverse();
            let rel_path = comps
                .into_iter()
                .map(|c| {
                    String::from_utf8(c).map_err(|_| {
                        SnapshotError::InvalidArgument(format!(
                            "non-UTF-8 /run/rvisor path for fd {fd}"
                        ))
                    })
                })
                .collect::<Result<Vec<_>, _>>()?
                .join("/");

            let desc_id = *desc_ids.entry(file).or_insert_with(|| {
                let id = next_desc_id;
                next_desc_id += 1;
                id
            });

            open_fds.push(GuestFsOpenFd {
                fd,
                rel_path,
                open_flags,
                cloexec: (fd_flags & FD_CLOEXEC) != 0,
                offset,
                desc_id,
                attr_open_id,
            });
        }

        let state = guestfs.export_snapshot_state(open_fds, |tg| {
            tasks.thread_group_meta(&thread, tg).map(|m| m.tgid)
        });
        if state.is_empty() {
            Ok(None)
        } else {
            Ok(Some(state.encode_bytes()))
        }
    }

    fn uncaptured_state(
        &self,
        allow_fs_capture: bool,
        allow_quiesced_volumes: bool,
    ) -> Option<&'static str> {
        if self.tty && !allow_fs_capture {
            return Some("the sandbox has a terminal");
        }
        if self.has_volumes && !allow_quiesced_volumes {
            return Some("the sandbox has mounted shared volumes");
        }
        if self.has_buckets {
            return Some("the sandbox has mounted cloud buckets");
        }
        if !(self.root_is_tmpfs || allow_fs_capture && self.image.is_some()) {
            return Some("the root filesystem is not captured");
        }
        let Some(vfs) = self.vfs.upgrade() else {
            return Some("the sandbox filesystem is gone");
        };
        if !allow_fs_capture {
            let thread = vfs.quiescence().register();
            let Some(init) = self.init_fds(&vfs, &thread) else {
                return Some("the sandbox filesystem is gone");
            };
            // Restore puts every task on one table: the baseline plus the guestfs descriptors
            // captured from init's. Every table in use has to be that table's equal.
            let (live, boot) = match self.kernel.upgrade() {
                Some(kernel) => (kernel.fd_tables(), None),
                None => (Vec::new(), self.fds.upgrade()),
            };
            let init_fds = fd_state(&init);
            if live.iter().any(|fds| fd_state(fds) != init_fds) {
                return Some("guest changed its open fds");
            }
            for fds in boot.iter().chain([&init]) {
                let cur_fds = fd_state(fds);
                if cur_fds != self.base_fds {
                    // Exempt open FDs mounted on `/run/rvisor`: they are captured into
                    // `SnapshotManifest::guestfs_state` alongside `/run/rvisor/signal`
                    // registrations, active `/run/rvisor/hold` records, and pending transaction
                    // state, and restored at their exact original FD numbers on resume/clone (#659).
                    let allowed = self.guestfs_mount.is_valid() && {
                        let pin = thread.pin();
                        let filtered: Vec<_> = cur_fds
                            .into_iter()
                            .filter(|&(_, file, _)| {
                                vfs.file_table()
                                    .meta_lockfree(&pin, file)
                                    .is_none_or(|m| m.mount != self.guestfs_mount)
                            })
                            .collect();
                        filtered == self.base_fds
                    };
                    if !allowed {
                        return Some("guest changed its open fds");
                    }
                }
            }
            if vfs.fs_contexts().snapshot(self.fs_ctx).ok() != self.base_ctx {
                return Some("guest changed its cwd, root, umask or controlling tty");
            }
            let unchanged = |(t, base): &(Weak<TmpFs>, _)| {
                t.upgrade().is_some_and(|t| tmpfs_usage(&t) == *base)
            };
            if !self.tmpfs.iter().all(unchanged) {
                return Some("guest changed a tmpfs");
            }
        }
        if vfs.mem_store().ever_paged() {
            return Some("guest mapped a tmpfs file");
        }
        if vfs.locks().any() {
            return Some("guest holds advisory file locks");
        }
        None
    }

    #[cfg(test)]
    pub(crate) fn detached() -> Self {
        Self {
            tty: false,
            tty_pty_id: None,
            tty_quiesce: None,
            has_volumes: false,
            has_buckets: false,
            volumes: None,
            root_is_tmpfs: true,
            image: None,
            vfs: Weak::new(),
            fs_ctx: Handle::INVALID,
            base_ctx: None,
            kernel: Weak::new(),
            fds: Weak::new(),
            base_fds: Vec::new(),
            guestfs_mount: Handle::INVALID,
            guestfs: Weak::new(),
            tmpfs: Vec::new(),
            scaffold: &super::MOUNTPOINTS,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_tty_quiesce_for_test(
        vfs: &Arc<Vfs>,
        fs_ctx: Handle<FsContext>,
        fds: &Arc<FdTable>,
        tty_pty_id: u64,
        tty_quiesce: TtySnapshotQuiesce,
    ) -> Self {
        Self {
            tty: true,
            tty_pty_id: Some(tty_pty_id),
            tty_quiesce: Some(tty_quiesce),
            has_volumes: false,
            has_buckets: false,
            volumes: None,
            root_is_tmpfs: true,
            image: None,
            vfs: Arc::downgrade(vfs),
            fs_ctx,
            base_ctx: None,
            kernel: Weak::new(),
            fds: Arc::downgrade(fds),
            base_fds: Vec::new(),
            guestfs_mount: Handle::INVALID,
            guestfs: Weak::new(),
            tmpfs: Vec::new(),
            scaffold: &super::MOUNTPOINTS,
        }
    }
}
