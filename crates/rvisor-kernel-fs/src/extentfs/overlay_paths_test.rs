use super::{
    EXTENT_ROOT_INO, ExtentFsConfig, ExtentImageSource, ExtentOverlayPaths, FileContentHost,
    ImageBlobId, ImageDirEntry, ImageExtentDesc, ImageInodeInfo, MemoryImageBuilder,
    MemoryImageSource, StandaloneFileContentHost,
};
use crate::abi::{MountFlags, OpenFlags};
use crate::fd_table::FdTable;
use crate::tmpfs::{TmpFs, TmpFsConfig};
use crate::vfs::Vfs;
use core::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::{Host, HostError, HostRegion, RegionId, with_scoped_host};
use rvisor_kernel_frames::ExtentPool;
use rvisor_kernel_table::QuiescenceDomain;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

#[allow(dead_code)]
#[repr(align(4096))]
struct TestPage([AtomicU8; 4096]);

#[derive(Default)]
struct OverlayTestHost {
    next: AtomicU64,
    clock: AtomicU64,
    regions: Mutex<HashMap<RegionId, Vec<TestPage>>>,
}

impl Host for OverlayTestHost {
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

struct CountingImageSource {
    inner: Arc<MemoryImageSource>,
    lookup_calls: AtomicU64,
    readdir_calls: AtomicU64,
}

impl CountingImageSource {
    fn new(inner: Arc<MemoryImageSource>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            lookup_calls: AtomicU64::new(0),
            readdir_calls: AtomicU64::new(0),
        })
    }

    fn reset_counts(&self) {
        self.lookup_calls.store(0, Ordering::SeqCst);
        self.readdir_calls.store(0, Ordering::SeqCst);
    }
}

impl ExtentImageSource for CountingImageSource {
    fn root_inode(&self) -> u64 {
        self.inner.root_inode()
    }

    fn lookup_child(&self, parent_id: u64, name: &[u8]) -> Result<Option<u64>, Errno> {
        self.lookup_calls.fetch_add(1, Ordering::Relaxed);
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

fn resolve_dir_path(dir_parents: &BTreeMap<u64, (u64, Vec<u8>)>, mut ino: u64) -> Option<String> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    while ino != EXTENT_ROOT_INO {
        let (parent, name) = dir_parents.get(&ino)?;
        parts.push(String::from_utf8_lossy(name).into_owned());
        ino = *parent;
        depth += 1;
        if depth > 256 {
            return None;
        }
    }
    parts.reverse();
    if parts.is_empty() {
        Some("/".into())
    } else {
        Some(format!("/{}", parts.join("/")))
    }
}

#[test]
fn overlay_changes_with_paths_resolves_deep_paths_with_zero_base_dir_scans() {
    static HOST: std::sync::OnceLock<OverlayTestHost> = std::sync::OnceLock::new();
    with_scoped_host(HOST.get_or_init(OverlayTestHost::default), || {
        let mut b = MemoryImageBuilder::new();
        let etc = b.add_dir(EXTENT_ROOT_INO, b"etc", 0o755);
        let nginx = b.add_dir(etc, b"nginx", 0o755);
        let conf_d = b.add_dir(nginx, b"conf.d", 0o755);
        let app_conf = b.add_file(conf_d, b"app.conf", 0o644, b"listen 80;\n");

        let var = b.add_dir(EXTENT_ROOT_INO, b"var", 0o755);
        let data = b.add_dir(var, b"data", 0o755);
        let _old_file = b.add_file(data, b"old.txt", 0o644, b"old content\n");
        let _obsolete = b.add_file(data, b"obsolete.txt", 0o644, b"remove me\n");
        let untouched = b.add_file(data, b"untouched.txt", 0o644, b"stay put\n");

        // Add 128 untouched base directories with files to prove O(dirty_inodes).
        let bulk = b.add_dir(EXTENT_ROOT_INO, b"bulk", 0o755);
        for i in 0..128u32 {
            let d = b.add_dir(bulk, format!("dir_{i}").as_bytes(), 0o755);
            b.add_file(d, b"file.txt", 0o644, b"untouched");
        }

        let spy = CountingImageSource::new(b.build());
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
        let pool = Arc::new(ExtentPool::new());
        let content_host = StandaloneFileContentHost::new(pool);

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

        // 1. In-place modify `/etc/nginx/conf.d/app.conf`.
        let fd = vfs
            .open(
                &thread,
                fs_ctx,
                &fd_table,
                b"/img/etc/nginx/conf.d/app.conf",
                OpenFlags::WRONLY | OpenFlags::TRUNC,
                0,
            )
            .unwrap();
        vfs.write(&thread, &fd_table, fd, b"listen 443;\n").unwrap();
        vfs.close(&thread, &fd_table, fd).unwrap();

        // 2. Add new file `/etc/nginx/conf.d/extra.conf`.
        let fd = vfs
            .open(
                &thread,
                fs_ctx,
                &fd_table,
                b"/img/etc/nginx/conf.d/extra.conf",
                OpenFlags::WRONLY | OpenFlags::CREAT | OpenFlags::TRUNC,
                0o644,
            )
            .unwrap();
        vfs.write(&thread, &fd_table, fd, b"server_name example.com;\n")
            .unwrap();
        vfs.close(&thread, &fd_table, fd).unwrap();

        // 3. Rename `/var/data/old.txt` -> `/var/data/moved.txt`.
        vfs.rename(
            &thread,
            fs_ctx,
            b"/img/var/data/old.txt",
            b"/img/var/data/moved.txt",
            0,
        )
        .unwrap();

        // 4. Delete `/var/data/obsolete.txt`.
        vfs.unlink(&thread, fs_ctx, b"/img/var/data/obsolete.txt")
            .unwrap();

        // Reset counters BEFORE calling `overlay_changes_with_paths`.
        spy.reset_counts();
        let ov_paths: ExtentOverlayPaths = efs.overlay_changes_with_paths(&thread).unwrap();

        assert_eq!(
            spy.lookup_calls.load(Ordering::SeqCst),
            0,
            "overlay_changes_with_paths must not call lookup_child on base image"
        );
        assert_eq!(
            spy.readdir_calls.load(Ordering::SeqCst),
            0,
            "overlay_changes_with_paths must not call readdir on base image"
        );

        // Verify ancestor path chains for dirty dirs and dirty base inodes.
        assert_eq!(
            resolve_dir_path(&ov_paths.dir_parents, conf_d).as_deref(),
            Some("/etc/nginx/conf.d")
        );
        assert_eq!(
            resolve_dir_path(&ov_paths.dir_parents, data).as_deref(),
            Some("/var/data")
        );
        assert_eq!(
            ov_paths.base_parents.get(&app_conf),
            Some(&vec![(conf_d, b"app.conf".to_vec())])
        );
        // Untouched bulk directory must NOT appear in `dir_parents`.
        assert!(!ov_paths.dir_parents.contains_key(&bulk));

        // Verify `read_file_bytes` works for dirty base, new overlay, and untouched base files.
        let mut buf = [0u8; 64];
        let n = efs.read_file_bytes(app_conf, 0, &mut buf).unwrap();
        assert_eq!(&buf[..n], b"listen 443;\n");

        let extra_ino = ov_paths
            .changes
            .dirs
            .iter()
            .find(|d| d.ino == conf_d)
            .unwrap()
            .entries
            .iter()
            .find(|(name, _)| name == b"extra.conf")
            .unwrap()
            .1;
        let n = efs.read_file_bytes(extra_ino, 0, &mut buf).unwrap();
        assert_eq!(&buf[..n], b"server_name example.com;\n");

        let n = efs.read_file_bytes(untouched, 0, &mut buf).unwrap();
        assert_eq!(&buf[..n], b"stay put\n");

        let _ = efs.unmount(&thread);
    });
}

struct BusyMappedHost {
    inner: Arc<StandaloneFileContentHost>,
    busy: core::sync::atomic::AtomicBool,
    ebusy_returns: AtomicU64,
}

impl super::FileContentHost for BusyMappedHost {
    fn create_file_content(
        &self,
        thread: &rvisor_kernel_table::RegisteredThread,
        size: u64,
        backing: Option<Arc<dyn rvisor_kernel_mm::FileBacking>>,
    ) -> Result<rvisor_kernel_table::Handle<rvisor_kernel_core::kind::FileContent>, Errno> {
        self.inner.create_file_content(thread, size, backing)
    }

    fn read_file(
        &self,
        fc: rvisor_kernel_table::Handle<rvisor_kernel_core::kind::FileContent>,
        offset: u64,
        dst: &mut [u8],
    ) -> Result<usize, Errno> {
        self.inner.read_file(fc, offset, dst)
    }

    fn write_file(
        &self,
        fc: rvisor_kernel_table::Handle<rvisor_kernel_core::kind::FileContent>,
        offset: u64,
        src: &[u8],
    ) -> Result<usize, Errno> {
        self.inner.write_file(fc, offset, src)
    }

    fn truncate_file(
        &self,
        fc: rvisor_kernel_table::Handle<rvisor_kernel_core::kind::FileContent>,
        new_size: u64,
    ) -> Result<(), Errno> {
        self.inner.truncate_file(fc, new_size)
    }

    fn file_size(
        &self,
        fc: rvisor_kernel_table::Handle<rvisor_kernel_core::kind::FileContent>,
    ) -> Result<u64, Errno> {
        self.inner.file_size(fc)
    }

    fn is_page_dirty_writable(
        &self,
        fc: rvisor_kernel_table::Handle<rvisor_kernel_core::kind::FileContent>,
        file_page: u64,
    ) -> bool {
        self.inner.is_page_dirty_writable(fc, file_page)
    }

    fn has_dirty_pages(
        &self,
        fc: rvisor_kernel_table::Handle<rvisor_kernel_core::kind::FileContent>,
    ) -> bool {
        self.inner.has_dirty_pages(fc)
    }

    fn resident_page_runs(
        &self,
        fc: rvisor_kernel_table::Handle<rvisor_kernel_core::kind::FileContent>,
    ) -> Result<Vec<(u64, u64, bool)>, Errno> {
        self.inner.resident_page_runs(fc)
    }

    fn destroy_file_content(
        &self,
        thread: &rvisor_kernel_table::RegisteredThread,
        fc: rvisor_kernel_table::Handle<rvisor_kernel_core::kind::FileContent>,
    ) -> Result<(), Errno> {
        if self.busy.load(Ordering::Acquire) {
            self.ebusy_returns.fetch_add(1, Ordering::AcqRel);
            return Err(Errno::EBUSY);
        }
        self.inner.destroy_file_content(thread, fc)
    }

    fn release_file_content(
        &self,
        thread: &rvisor_kernel_table::RegisteredThread,
        fc: rvisor_kernel_table::Handle<rvisor_kernel_core::kind::FileContent>,
    ) {
        self.inner.release_file_content(thread, fc)
    }
}

#[test]
fn clean_eviction_with_ebusy_mmap_preserves_base_parents_for_later_dirty_write() {
    static HOST: std::sync::OnceLock<OverlayTestHost> = std::sync::OnceLock::new();
    with_scoped_host(HOST.get_or_init(OverlayTestHost::default), || {
        let mut b = MemoryImageBuilder::new();
        let etc = b.add_dir(EXTENT_ROOT_INO, b"etc", 0o755);
        let mapped_ino = b.add_file(etc, b"mapped.bin", 0o644, b"original\n");

        let image = b.build();
        let q = QuiescenceDomain::new();
        let vfs = Vfs::new(Arc::clone(&q)).unwrap();
        let mut thread = q.register();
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
        let busy_host = Arc::new(BusyMappedHost {
            inner: StandaloneFileContentHost::new(Arc::new(ExtentPool::new())),
            busy: core::sync::atomic::AtomicBool::new(true),
            ebusy_returns: AtomicU64::new(0),
        });

        vfs.mkdir(&thread, fs_ctx, b"/img", 0o755).unwrap();
        let efs = vfs
            .mount_extentfs(
                &thread,
                fs_ctx,
                b"/img",
                Arc::clone(&image) as Arc<dyn ExtentImageSource>,
                Arc::clone(&busy_host) as Arc<dyn FileContentHost>,
                ExtentFsConfig {
                    budget: crate::fs::FsBudget {
                        max_dentries: Some(0),
                        max_bytes: None,
                    },
                    ..ExtentFsConfig::default()
                },
            )
            .unwrap();

        // Open and close clean base file (simulating a process that mmap'd then closed fd).
        let fd = vfs
            .open(
                &thread,
                fs_ctx,
                &fd_table,
                b"/img/etc/mapped.bin",
                OpenFlags::RDONLY,
                0,
            )
            .unwrap();
        vfs.close(&thread, &fd_table, fd).unwrap();
        let fc = efs
            .file_content_for_ino(mapped_ino)
            .expect("live FileContent for base file");

        // Force clean eviction while `destroy_file_content` returns EBUSY (`MAP_SHARED` mapped).
        let _ = efs.filesystem().evict_to_budget(&mut thread);
        assert!(
            busy_host.ebusy_returns.load(Ordering::Acquire) >= 1,
            "evict_to_budget must have hit destroy_file_content -> EBUSY"
        );

        // Now dirty the still-mapped `FileContent` directly (as a `MAP_SHARED` write does).
        busy_host.inner.write_file(fc, 0, b"mutated!\n").unwrap();

        let ov_paths = efs.overlay_changes_with_paths(&thread).unwrap();
        assert_eq!(
            ov_paths.base_parents.get(&mapped_ino),
            Some(&vec![(etc, b"mapped.bin".to_vec())]),
            "base_parents must survive EBUSY clean eviction for MAP_SHARED dirtying"
        );

        busy_host.busy.store(false, Ordering::Release);
        let _ = efs.unmount(&thread);
    });
}
