#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]

//! Tests for `/etc/resolv.conf` installation when a sandbox attaches a switch
//! NIC (`SandboxFsConfig::nic = Some(...)`) across `Empty`, `HostDir` (including
//! dangling symlinks like stock Ubuntu's `/run/systemd/resolve/stub-resolv.conf`),
//! and `ExtentFs` (`RootSource::Image`) copy-up roots (#800 Item 2).

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_frames::ExtentPool;
use rvisor_kernel_fs::{
    DT_DIR, DT_LNK, DT_REG, EXTENT_ROOT_INO, ExtentImageSource, FdTable, ImageBlobId,
    ImageDirEntry, ImageExtentDesc, ImageInodeInfo, OpenFlags, S_IFDIR, S_IFLNK, S_IFREG,
    StandaloneFileContentHost,
};
use rvisor_kernel_table::QuiescenceDomain;
use rvisor_kernel_task::TaskTables;
use rvisor_warden::NicSource;
use rvisor_warden::fs_mount::{DEFAULT_NIC_RESOLV_CONF, RootSource, SandboxFs, SandboxFsConfig};
use rvisor_warden::runtime::ensure_host_initialized;

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Default)]
struct TestImage {
    inodes: HashMap<u64, (ImageInodeInfo, Vec<ImageDirEntry>, Vec<u8>)>,
}

impl TestImage {
    fn add(&mut self, parent: u64, name: &[u8], mode: u32, data: &[u8]) -> u64 {
        let id = self.inodes.len() as u64 + 1;
        let info = ImageInodeInfo {
            id,
            mode,
            uid: 0,
            gid: 0,
            size: data.len() as u64,
            mtime_ns: 0,
            nlink: if mode & S_IFDIR != 0 { 2 } else { 1 },
            rdev: 0,
        };
        self.inodes.insert(id, (info, Vec::new(), data.to_vec()));
        if id != EXTENT_ROOT_INO {
            let d_type = match mode & 0o170000 {
                S_IFDIR => DT_DIR,
                S_IFLNK => DT_LNK,
                _ => DT_REG,
            };
            self.inodes.get_mut(&parent).unwrap().1.push(ImageDirEntry {
                name: name.to_vec(),
                inode_id: id,
                d_type,
            });
        }
        id
    }

    fn get(&self, id: u64) -> Result<&(ImageInodeInfo, Vec<ImageDirEntry>, Vec<u8>), Errno> {
        self.inodes.get(&id).ok_or(Errno::ENOENT)
    }
}

impl ExtentImageSource for TestImage {
    fn lookup_child(&self, parent_id: u64, name: &[u8]) -> Result<Option<u64>, Errno> {
        Ok(self
            .get(parent_id)?
            .1
            .iter()
            .find(|e| e.name == name)
            .map(|e| e.inode_id))
    }

    fn readdir(&self, dir_id: u64) -> Result<Vec<ImageDirEntry>, Errno> {
        Ok(self.get(dir_id)?.1.clone())
    }

    fn inode_info(&self, id: u64) -> Result<Option<ImageInodeInfo>, Errno> {
        Ok(self.inodes.get(&id).map(|i| i.0))
    }

    fn read_symlink(&self, id: u64) -> Result<Vec<u8>, Errno> {
        Ok(self.get(id)?.2.clone())
    }

    fn file_extents(&self, id: u64) -> Result<Vec<ImageExtentDesc>, Errno> {
        let size = self.get(id)?.0.size;
        Ok((size > 0)
            .then_some(ImageExtentDesc {
                file_offset: 0,
                len: size,
                blob_id: ImageBlobId::from_u64(id),
                blob_offset: 0,
            })
            .into_iter()
            .collect())
    }

    fn read_blob_range(
        &self,
        blob_id: ImageBlobId,
        offset: u64,
        dst: &mut [u8],
    ) -> Result<usize, Errno> {
        let id = u64::from_le_bytes(blob_id.0[..8].try_into().unwrap());
        let data = &self.get(id)?.2;
        let start = (offset as usize).min(data.len());
        let n = dst.len().min(data.len() - start);
        dst[..n].copy_from_slice(&data[start..start + n]);
        Ok(n)
    }
}

fn read_vfs_file(sandbox: &SandboxFs, path: &[u8]) -> Result<Vec<u8>, Errno> {
    let thread = sandbox.vfs().quiescence().register();
    let fds = FdTable::new(4);
    let fd = sandbox
        .vfs()
        .open(&thread, sandbox.fs_ctx(), &fds, path, OpenFlags::RDONLY, 0)?;
    let mut out = Vec::new();
    let mut buf = [0u8; 256];
    loop {
        match sandbox.vfs().read(&thread, &fds, fd, &mut buf) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(e) => {
                let _ = sandbox.vfs().close(&thread, &fds, fd);
                return Err(e);
            }
        }
    }
    let _ = sandbox.vfs().close(&thread, &fds, fd);
    Ok(out)
}

fn build_fs(root: RootSource, with_nic: bool) -> SandboxFs {
    ensure_host_initialized();
    let quiescence = QuiescenceDomain::new();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).expect("task tables"));
    let thread = quiescence.register();
    let pool = Arc::new(ExtentPool::with_min_slab_pages(64));
    let content_host = StandaloneFileContentHost::new(pool);
    let mut config = SandboxFsConfig::with_root(root);
    if with_nic {
        config.nic = Some(NicSource::Connect(PathBuf::from("/unused-nic-placeholder")));
    }
    SandboxFs::build(&thread, &tasks, content_host, config).expect("build sandbox fs")
}

#[test]
fn empty_root_writes_resolv_conf_only_when_nic_attached() {
    let without = build_fs(RootSource::Empty, false);
    assert_eq!(
        read_vfs_file(&without, b"/etc/resolv.conf"),
        Err(Errno::ENOENT)
    );

    let with = build_fs(RootSource::Empty, true);
    assert_eq!(
        read_vfs_file(&with, b"/etc/resolv.conf").expect("read /etc/resolv.conf"),
        DEFAULT_NIC_RESOLV_CONF
    );
    let thread = with.vfs().quiescence().register();
    let stat = with
        .vfs()
        .lstat(&thread, with.fs_ctx(), b"/etc/resolv.conf")
        .expect("lstat /etc/resolv.conf");
    assert_eq!(stat.mode & 0o170000, S_IFREG);
    assert_eq!(stat.mode & 0o777, 0o644);
}

#[test]
fn host_dir_replaces_dangling_resolv_conf_symlink_and_preserves_without_nic() {
    let tmp = TempDir::new("rvisor-resolv-hostdir");
    fs::create_dir_all(tmp.0.join("etc")).expect("mkdir etc");
    symlink(
        "/run/systemd/resolve/stub-resolv.conf",
        tmp.0.join("etc/resolv.conf"),
    )
    .expect("create dangling symlink");

    // Without NIC, the dangling symlink remains untouched (open returns ENOENT).
    let without = build_fs(RootSource::HostDir(tmp.0.clone()), false);
    assert_eq!(
        read_vfs_file(&without, b"/etc/resolv.conf"),
        Err(Errno::ENOENT)
    );

    // With NIC, the dangling symlink is unlinked and replaced with a regular file.
    let with = build_fs(RootSource::HostDir(tmp.0.clone()), true);
    assert_eq!(
        read_vfs_file(&with, b"/etc/resolv.conf").expect("read /etc/resolv.conf"),
        DEFAULT_NIC_RESOLV_CONF
    );
    let thread = with.vfs().quiescence().register();
    let stat = with
        .vfs()
        .lstat(&thread, with.fs_ctx(), b"/etc/resolv.conf")
        .expect("lstat /etc/resolv.conf");
    assert_eq!(stat.mode & 0o170000, S_IFREG);
    // And `/run/systemd/resolve/stub-resolv.conf` was NOT created (symlink was unlinked, not followed).
    assert_eq!(
        read_vfs_file(&with, b"/run/systemd/resolve/stub-resolv.conf"),
        Err(Errno::ENOENT)
    );
}

#[test]
fn extentfs_image_copies_up_resolv_conf_over_regular_file_and_dangling_symlink() {
    // Case A: base image has an existing regular `/etc/resolv.conf`.
    let mut reg_img = TestImage::default();
    let root = reg_img.add(0, b"", S_IFDIR | 0o755, b"");
    let etc = reg_img.add(root, b"etc", S_IFDIR | 0o755, b"");
    reg_img.add(
        etc,
        b"resolv.conf",
        S_IFREG | 0o644,
        b"nameserver 8.8.8.8\n",
    );
    let reg_image: Arc<dyn ExtentImageSource> = Arc::new(reg_img);

    let without_reg = build_fs(RootSource::Image(Arc::clone(&reg_image)), false);
    assert_eq!(
        read_vfs_file(&without_reg, b"/etc/resolv.conf").expect("read base image resolv.conf"),
        b"nameserver 8.8.8.8\n"
    );

    let with_reg = build_fs(RootSource::Image(Arc::clone(&reg_image)), true);
    assert_eq!(
        read_vfs_file(&with_reg, b"/etc/resolv.conf").expect("read copied-up resolv.conf"),
        DEFAULT_NIC_RESOLV_CONF
    );

    // Case B: base image has a dangling symlink `/etc/resolv.conf -> /run/systemd/resolve/stub-resolv.conf`.
    let mut lnk_img = TestImage::default();
    let root = lnk_img.add(0, b"", S_IFDIR | 0o755, b"");
    let etc = lnk_img.add(root, b"etc", S_IFDIR | 0o755, b"");
    lnk_img.add(
        etc,
        b"resolv.conf",
        S_IFLNK | 0o777,
        b"/run/systemd/resolve/stub-resolv.conf",
    );
    let lnk_image: Arc<dyn ExtentImageSource> = Arc::new(lnk_img);

    let with_lnk = build_fs(RootSource::Image(Arc::clone(&lnk_image)), true);
    assert_eq!(
        read_vfs_file(&with_lnk, b"/etc/resolv.conf").expect("read replaced symlink resolv.conf"),
        DEFAULT_NIC_RESOLV_CONF
    );
    let thread = with_lnk.vfs().quiescence().register();
    let stat = with_lnk
        .vfs()
        .lstat(&thread, with_lnk.fs_ctx(), b"/etc/resolv.conf")
        .expect("lstat copied-up /etc/resolv.conf");
    assert_eq!(stat.mode & 0o170000, S_IFREG);
    assert_eq!(stat.mode & 0o777, 0o644);
}
