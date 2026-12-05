use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::{Host, HostError, HostRegion, RegionId, with_scoped_host};
use rvisor_kernel_frames::ExtentPool;
use rvisor_kernel_fs::{
    EXTENT_ROOT_INO, ExtentFsConfig, ExtentImageSource, FdTable, ImageBlobId, ImageDirEntry,
    ImageExtentDesc, ImageInodeInfo, MemoryImageBuilder, MemoryImageSource, MountFlags, OpenFlags,
    StandaloneFileContentHost, TmpFs, TmpFsConfig, Vfs,
};
use rvisor_kernel_table::QuiescenceDomain;

use super::{FsDiffFileKind, FsDiffOptions, compute_extent_fs_diff};

#[allow(dead_code)]
#[repr(align(4096))]
struct TestPage([AtomicU8; 4096]);

#[derive(Default)]
struct DiffTestHost {
    next: AtomicU64,
    clock: AtomicU64,
    regions: Mutex<HashMap<RegionId, Vec<TestPage>>>,
}

impl Host for DiffTestHost {
    fn page_size(&self) -> usize {
        4096
    }

    fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
        let pages: Vec<TestPage> = (0..len.div_ceil(4096))
            .map(|_| TestPage([const { AtomicU8::new(0) }; 4096]))
            .collect();
        let (base, len) = (pages.as_ptr().expose_provenance(), pages.len() * 4096);
        let id = RegionId(self.next.fetch_add(1, Ordering::Relaxed) + 1);
        self.regions.lock().unwrap().insert(id, pages);
        Ok(HostRegion { id, base, len })
    }

    fn alloc_backing(&self, len: usize) -> Result<HostRegion, HostError> {
        self.alloc_region(len)
    }

    fn map_readonly_private(&self, _: u64, _: u64, _: usize) -> Result<HostRegion, HostError> {
        Err(HostError::Unsupported)
    }

    fn release_region(&self, region: RegionId) -> Result<(), HostError> {
        self.regions.lock().unwrap().remove(&region);
        Ok(())
    }

    fn discard_pages(&self, _: RegionId, _: usize, _: usize) -> Result<(), HostError> {
        Ok(())
    }

    fn dirty_pages(
        &self,
        _: RegionId,
        _: usize,
        _: usize,
        b: &mut [u64],
    ) -> Result<usize, HostError> {
        b.fill(0);
        Ok(0)
    }

    fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError> {
        buf.fill(0x5A);
        Ok(())
    }

    fn monotonic_nanos(&self) -> u64 {
        self.clock.fetch_add(1_000, Ordering::Relaxed) + 1_000
    }

    fn boottime_nanos(&self) -> u64 {
        self.monotonic_nanos()
    }

    fn realtime_nanos(&self) -> u64 {
        1_750_000_000_000_000_000u64 + self.monotonic_nanos()
    }

    fn write_console(&self, _: &[u8]) {}
}

struct SpyImageSource {
    inner: Arc<MemoryImageSource>,
    readdir_calls: AtomicU64,
    lookup_parents: Mutex<HashSet<u64>>,
}

impl SpyImageSource {
    fn new(inner: Arc<MemoryImageSource>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            readdir_calls: AtomicU64::new(0),
            lookup_parents: Mutex::new(HashSet::new()),
        })
    }

    fn reset(&self) {
        self.readdir_calls.store(0, Ordering::SeqCst);
        self.lookup_parents.lock().unwrap().clear();
    }
}

impl ExtentImageSource for SpyImageSource {
    fn root_inode(&self) -> u64 {
        self.inner.root_inode()
    }

    fn lookup_child(&self, parent_id: u64, name: &[u8]) -> Result<Option<u64>, Errno> {
        self.lookup_parents.lock().unwrap().insert(parent_id);
        self.inner.lookup_child(parent_id, name)
    }

    fn readdir(&self, dir_id: u64) -> Result<Vec<ImageDirEntry>, Errno> {
        self.readdir_calls.fetch_add(1, Ordering::Relaxed);
        self.inner.readdir(dir_id)
    }

    fn inode_info(&self, id: u64) -> Result<Option<ImageInodeInfo>, Errno> {
        self.inner.inode_info(id)
    }

    fn read_symlink(&self, id: u64) -> Result<Vec<u8>, Errno> {
        self.inner.read_symlink(id)
    }

    fn file_extents(&self, id: u64) -> Result<Vec<ImageExtentDesc>, Errno> {
        self.inner.file_extents(id)
    }

    fn read_blob_range(
        &self,
        blob_id: ImageBlobId,
        offset: u64,
        dst: &mut [u8],
    ) -> Result<usize, Errno> {
        self.inner.read_blob_range(blob_id, offset, dst)
    }
}

fn write_file(
    vfs: &Vfs,
    thread: &rvisor_kernel_table::RegisteredThread,
    fs_ctx: rvisor_kernel_table::Handle<rvisor_kernel_core::kind::FsContext>,
    fd_table: &FdTable,
    path: &[u8],
    data: &[u8],
) {
    let fd = vfs
        .open(
            thread,
            fs_ctx,
            fd_table,
            path,
            OpenFlags::WRONLY | OpenFlags::CREAT | OpenFlags::TRUNC,
            0o644,
        )
        .unwrap();
    if !data.is_empty() {
        vfs.write(thread, fd_table, fd, data).unwrap();
    }
    vfs.close(thread, fd_table, fd).unwrap();
}

fn test_host() -> &'static DiffTestHost {
    static HOST: std::sync::OnceLock<DiffTestHost> = std::sync::OnceLock::new();
    HOST.get_or_init(DiffTestHost::default)
}

#[test]
fn fs_diff_is_o_dirty_inodes_with_1000_plus_untouched_base_files() {
    with_scoped_host(test_host(), || {
        let mut b = MemoryImageBuilder::new();
        let etc = b.add_dir(EXTENT_ROOT_INO, b"etc", 0o755);
        b.add_file(etc, b"app.conf", 0o644, b"port=80\n");

        // 40 untouched directories x 30 files = 1,200 untouched base files.
        let mut untouched_dirs = HashSet::new();
        let usr = b.add_dir(EXTENT_ROOT_INO, b"usr", 0o755);
        untouched_dirs.insert(usr);
        for d_idx in 0..40u32 {
            let sub = b.add_dir(usr, format!("pkg_{d_idx}").as_bytes(), 0o755);
            untouched_dirs.insert(sub);
            for f_idx in 0..30u32 {
                b.add_file(sub, format!("f_{f_idx}.dat").as_bytes(), 0o644, b"base");
            }
        }

        let spy = SpyImageSource::new(b.build());
        let q = QuiescenceDomain::new();
        let vfs = Vfs::new(Arc::clone(&q)).unwrap();
        let thread = q.register();
        let root_fs = TmpFs::new(
            Arc::clone(&q),
            &thread,
            TmpFsConfig::default(),
            Arc::clone(vfs.mem_store()),
        )
        .unwrap();
        vfs.mount_root(&thread, root_fs.filesystem(), MountFlags::EMPTY)
            .unwrap();
        let fs_ctx = vfs.create_root_fs_context(&thread, 0o022).unwrap();
        let fd_table = FdTable::new(16);
        let content_host = StandaloneFileContentHost::new(Arc::new(ExtentPool::new()));

        vfs.mkdir(&thread, fs_ctx, b"/img", 0o755).unwrap();
        let efs = vfs
            .mount_extentfs(
                &thread,
                fs_ctx,
                b"/img",
                Arc::clone(&spy) as Arc<dyn ExtentImageSource>,
                content_host,
                ExtentFsConfig::default(),
            )
            .unwrap();

        // Touch only `/etc/app.conf` and create `/etc/new.conf`.
        write_file(
            &vfs,
            &thread,
            fs_ctx,
            &fd_table,
            b"/img/etc/app.conf",
            b"port=443\n",
        );
        write_file(
            &vfs,
            &thread,
            fs_ctx,
            &fd_table,
            b"/img/etc/new.conf",
            b"tls=on\n",
        );

        spy.reset();
        let diff = compute_extent_fs_diff(
            &efs,
            &thread,
            spy.as_ref(),
            &[b"/proc", b"/sys", b"/dev"],
            &FsDiffOptions::default(),
        )
        .unwrap();

        assert_eq!(
            spy.readdir_calls.load(Ordering::SeqCst),
            0,
            "compute_extent_fs_diff must NEVER call readdir"
        );
        let looked_up = spy.lookup_parents.lock().unwrap();
        for dir in &untouched_dirs {
            assert!(
                !looked_up.contains(dir),
                "untouched base directory {dir} must not be queried"
            );
        }

        assert_eq!(diff.added.len(), 1);
        assert_eq!(diff.added[0].path, "/etc/new.conf");
        assert_eq!(diff.modified.len(), 1);
        assert_eq!(diff.modified[0].path, "/etc/app.conf");
        assert!(diff.deleted.is_empty());
        assert_eq!(diff.total_changes(), 2);
        assert!(!diff.is_empty());

        let _ = efs.unmount(&thread);
    });
}

#[test]
fn fs_diff_classifies_all_mutation_kinds_and_scaffold_filtering() {
    with_scoped_host(test_host(), || {
        let mut b = MemoryImageBuilder::new();
        let etc = b.add_dir(EXTENT_ROOT_INO, b"etc", 0o755);
        b.add_file(etc, b"replace_me.txt", 0o644, b"old\n");
        b.add_file(etc, b"rename_src.txt", 0o644, b"moved\n");
        b.add_file(etc, b"chmod_me.txt", 0o644, b"unchanged content\n");
        b.add_file(etc, b"delete_me.txt", 0o644, b"bye\n");

        let image = b.build();
        let q = QuiescenceDomain::new();
        let vfs = Vfs::new(Arc::clone(&q)).unwrap();
        let thread = q.register();
        let root_fs = TmpFs::new(
            Arc::clone(&q),
            &thread,
            TmpFsConfig::default(),
            Arc::clone(vfs.mem_store()),
        )
        .unwrap();
        vfs.mount_root(&thread, root_fs.filesystem(), MountFlags::EMPTY)
            .unwrap();
        let fs_ctx = vfs.create_root_fs_context(&thread, 0o022).unwrap();
        let fd_table = FdTable::new(16);
        let content_host = StandaloneFileContentHost::new(Arc::new(ExtentPool::new()));

        vfs.mkdir(&thread, fs_ctx, b"/img", 0o755).unwrap();
        let efs = vfs
            .mount_extentfs(
                &thread,
                fs_ctx,
                b"/img",
                Arc::clone(&image) as Arc<dyn ExtentImageSource>,
                content_host,
                ExtentFsConfig::default(),
            )
            .unwrap();

        // 1. Atomic replace via unlink + recreate -> Modified (NOT deleted+added).
        vfs.unlink(&thread, fs_ctx, b"/img/etc/replace_me.txt")
            .unwrap();
        write_file(
            &vfs,
            &thread,
            fs_ctx,
            &fd_table,
            b"/img/etc/replace_me.txt",
            b"replaced!\n",
        );

        // 2. Rename base file -> src Deleted, dst Added.
        vfs.rename(
            &thread,
            fs_ctx,
            b"/img/etc/rename_src.txt",
            b"/img/etc/rename_dst.txt",
            0,
        )
        .unwrap();

        // 3. Metadata-only chmod -> Modified with delta_bytes == 0.
        vfs.chmod(&thread, fs_ctx, b"/img/etc/chmod_me.txt", 0o600)
            .unwrap();

        // 4. Delete base file -> Deleted.
        vfs.unlink(&thread, fs_ctx, b"/img/etc/delete_me.txt")
            .unwrap();

        // 5. Create then delete new file -> net-zero, omitted.
        write_file(
            &vfs,
            &thread,
            fs_ctx,
            &fd_table,
            b"/img/etc/temp.txt",
            b"ephemeral",
        );
        vfs.unlink(&thread, fs_ctx, b"/img/etc/temp.txt").unwrap();

        // 6. Symlink creation -> Added (Symlink).
        vfs.symlink(&thread, fs_ctx, b"rename_dst.txt", b"/img/etc/link")
            .unwrap();

        // 7. Empty warden scaffold dirs `/proc` and `/run/rvisor`.
        vfs.mkdir(&thread, fs_ctx, b"/img/proc", 0o755).unwrap();
        vfs.mkdir(&thread, fs_ctx, b"/img/run", 0o755).unwrap();
        vfs.mkdir(&thread, fs_ctx, b"/img/run/rvisor", 0o755)
            .unwrap();

        let scaffold: &[&[u8]] = &[b"/proc", b"/run", b"/run/rvisor"];
        let diff = compute_extent_fs_diff(
            &efs,
            &thread,
            image.as_ref(),
            scaffold,
            &FsDiffOptions::default(),
        )
        .unwrap();

        let added_paths: Vec<&str> = diff.added.iter().map(|e| e.path.as_str()).collect();
        let mod_paths: Vec<&str> = diff.modified.iter().map(|e| e.path.as_str()).collect();
        let del_paths: Vec<&str> = diff.deleted.iter().map(|e| e.path.as_str()).collect();

        assert_eq!(added_paths, vec!["/etc/link", "/etc/rename_dst.txt"]);
        assert_eq!(diff.added[0].kind, FsDiffFileKind::Symlink);
        assert_eq!(mod_paths, vec!["/etc/chmod_me.txt", "/etc/replace_me.txt"]);
        assert_eq!(diff.modified[0].delta_bytes, 0);
        assert_eq!(diff.modified[0].mode & 0o777, 0o600);
        assert_eq!(diff.modified[1].old_size, Some(4));
        assert_eq!(diff.modified[1].size, 10);
        assert_eq!(del_paths, vec!["/etc/delete_me.txt", "/etc/rename_src.txt"]);

        // With `exclude_scaffold_dirs: false`, scaffold dirs appear in `added`.
        let diff_with_scaffold = compute_extent_fs_diff(
            &efs,
            &thread,
            image.as_ref(),
            scaffold,
            &FsDiffOptions {
                exclude_scaffold_dirs: false,
                ..FsDiffOptions::default()
            },
        )
        .unwrap();
        assert!(
            diff_with_scaffold
                .added
                .iter()
                .any(|e| e.path == "/proc" && e.kind == FsDiffFileKind::Directory)
        );
        assert!(
            diff_with_scaffold
                .added
                .iter()
                .any(|e| e.path == "/run/rvisor" && e.kind == FsDiffFileKind::Directory)
        );

        let _ = efs.unmount(&thread);
    });
}

#[test]
fn fs_diff_unified_patch_handles_text_binary_and_truncation() {
    with_scoped_host(test_host(), || {
        let mut b = MemoryImageBuilder::new();
        let etc = b.add_dir(EXTENT_ROOT_INO, b"etc", 0o755);
        b.add_file(etc, b"a_text.conf", 0o644, b"line1\nline2\nline3\n");
        b.add_file(etc, b"b_bin.dat", 0o644, b"\x00\x01\x02\x03");
        b.add_file(etc, b"c_del.txt", 0o644, b"gone\n");

        let image = b.build();
        let q = QuiescenceDomain::new();
        let vfs = Vfs::new(Arc::clone(&q)).unwrap();
        let thread = q.register();
        let root_fs = TmpFs::new(
            Arc::clone(&q),
            &thread,
            TmpFsConfig::default(),
            Arc::clone(vfs.mem_store()),
        )
        .unwrap();
        vfs.mount_root(&thread, root_fs.filesystem(), MountFlags::EMPTY)
            .unwrap();
        let fs_ctx = vfs.create_root_fs_context(&thread, 0o022).unwrap();
        let fd_table = FdTable::new(16);
        let content_host = StandaloneFileContentHost::new(Arc::new(ExtentPool::new()));

        vfs.mkdir(&thread, fs_ctx, b"/img", 0o755).unwrap();
        let efs = vfs
            .mount_extentfs(
                &thread,
                fs_ctx,
                b"/img",
                Arc::clone(&image) as Arc<dyn ExtentImageSource>,
                content_host,
                ExtentFsConfig::default(),
            )
            .unwrap();

        write_file(
            &vfs,
            &thread,
            fs_ctx,
            &fd_table,
            b"/img/etc/a_text.conf",
            b"line1\nline2_edited\nline3\n",
        );
        write_file(
            &vfs,
            &thread,
            fs_ctx,
            &fd_table,
            b"/img/etc/b_bin.dat",
            b"\x00\xff\xfe",
        );
        vfs.unlink(&thread, fs_ctx, b"/img/etc/c_del.txt").unwrap();
        write_file(
            &vfs,
            &thread,
            fs_ctx,
            &fd_table,
            b"/img/etc/d_new.txt",
            b"brand new\n",
        );

        let diff = compute_extent_fs_diff(
            &efs,
            &thread,
            image.as_ref(),
            &[],
            &FsDiffOptions {
                include_patch: true,
                ..FsDiffOptions::default()
            },
        )
        .unwrap();

        let patch = diff.patch.as_deref().expect("patch must be present");
        assert!(!diff.patch_truncated);
        assert!(patch.contains("--- a/etc/a_text.conf\n+++ b/etc/a_text.conf\n"));
        assert!(patch.contains("-line2\n+line2_edited\n"));
        assert!(patch.contains("Binary files a/etc/b_bin.dat and b/etc/b_bin.dat differ\n"));
        assert!(patch.contains("--- a/etc/c_del.txt\n+++ /dev/null\n"));
        assert!(patch.contains("-gone\n"));
        assert!(patch.contains("--- /dev/null\n+++ b/etc/d_new.txt\n"));
        assert!(patch.contains("+brand new\n"));

        // Verify `max_file_bytes` skip sets `patch_truncated`.
        let small_file_diff = compute_extent_fs_diff(
            &efs,
            &thread,
            image.as_ref(),
            &[],
            &FsDiffOptions {
                include_patch: true,
                max_file_bytes: 8,
                ..FsDiffOptions::default()
            },
        )
        .unwrap();
        assert!(small_file_diff.patch_truncated);
        assert!(
            small_file_diff
                .patch
                .as_deref()
                .unwrap()
                .contains("exceeds max_file_bytes")
        );

        // Verify `max_patch_bytes` bounds output cleanly on UTF-8 boundary.
        let capped_diff = compute_extent_fs_diff(
            &efs,
            &thread,
            image.as_ref(),
            &[],
            &FsDiffOptions {
                include_patch: true,
                max_patch_bytes: 32,
                ..FsDiffOptions::default()
            },
        )
        .unwrap();
        assert!(capped_diff.patch_truncated);
        assert!(capped_diff.patch.as_deref().unwrap().len() <= 32);

        let _ = efs.unmount(&thread);
    });
}
