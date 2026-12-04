//! ExtentFs F3 `FileContent` + `MmManager` mmap coherence, `SIGBUS` truncate,
//! side-by-side multi-image mounts, dentry eviction, edge cases, and concurrent stress.

#![forbid(unsafe_code)]

mod extentfs_proc_common;

use extentfs_proc_common::{PAGE_U64, TestEnv, TestPlatform, new_standalone_host};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::mm::{MAP_PRIVATE, MAP_SHARED};
use rvisor_kernel_core::{Access, Prot};
use rvisor_kernel_frames::{ExtentPool, PAGE_SIZE};
use rvisor_kernel_fs::{
    ExtentFsConfig, ExtentImageSource, FdTable, FileContentHost, FsBudget, ImageBlobId,
    ImageDirEntry, ImageExtentDesc, ImageInodeInfo, MemoryImageBuilder, OpenFlags, ProcFsConfig,
    S_ALLPERMS,
};
use rvisor_kernel_mm::{FaultError, MmConfig, MmManager};
use rvisor_kernel_table::{DeferredList, TableSet, held_lock_count};
use rvisor_kernel_task::{ExitStatus, ForkOptions, TaskHandleSet, WNOHANG};
use std::sync::Arc;
use std::thread;

/// `MemoryImageSource` that opts in to [`ExtentImageSource::direct_reads`].
struct DirectReads(Arc<dyn ExtentImageSource>);

impl ExtentImageSource for DirectReads {
    fn lookup_child(&self, parent_id: u64, name: &[u8]) -> Result<Option<u64>, Errno> {
        self.0.lookup_child(parent_id, name)
    }
    fn readdir(&self, dir_id: u64) -> Result<Vec<ImageDirEntry>, Errno> {
        self.0.readdir(dir_id)
    }
    fn inode_info(&self, id: u64) -> Result<Option<ImageInodeInfo>, Errno> {
        self.0.inode_info(id)
    }
    fn read_symlink(&self, id: u64) -> Result<Vec<u8>, Errno> {
        self.0.read_symlink(id)
    }
    fn file_extents(&self, id: u64) -> Result<Vec<ImageExtentDesc>, Errno> {
        self.0.file_extents(id)
    }
    fn read_blob_range(&self, id: ImageBlobId, off: u64, dst: &mut [u8]) -> Result<usize, Errno> {
        self.0.read_blob_range(id, off, dst)
    }
    fn direct_reads(&self) -> bool {
        true
    }
}

#[test]
fn extentfs_f3_file_content_mmap_coherence_and_truncate_sigbus() {
    mmap_coherence_and_truncate_sigbus(false);
}

/// Reads of an unmodified base file bypass the page cache; once a `MAP_SHARED` store, a
/// `pwrite` or a truncate has touched the file, reads see exactly what the mappings see.
#[test]
fn extentfs_direct_reads_mmap_coherence_and_truncate_sigbus() {
    mmap_coherence_and_truncate_sigbus(true);
}

fn mmap_coherence_and_truncate_sigbus(direct: bool) {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/mm", 0o755)
        .unwrap();

    // Wire ExtentFs directly to a real F3 `MmManager<TestPlatform>`.
    let pool = Arc::new(ExtentPool::new());
    let platform = TestPlatform::new();
    let mm_tables = TableSet::new(Arc::clone(&env.quiescence));
    let mm = Arc::new(
        MmManager::new(
            &mm_tables,
            Arc::clone(&pool),
            Arc::clone(&platform),
            MmConfig::default(),
        )
        .expect("MmManager"),
    );

    // Base image with a 3-page regular file (single 12 KiB extent).
    let mut initial = vec![0u8; 3 * PAGE_SIZE];
    initial[..PAGE_SIZE].fill(0x11);
    initial[PAGE_SIZE..2 * PAGE_SIZE].fill(0x22);
    initial[2 * PAGE_SIZE..].fill(0x33);

    let mut b = MemoryImageBuilder::new();
    b.add_file(1, b"mapped.bin", 0o644, &initial);
    let image: Arc<dyn ExtentImageSource> = match direct {
        true => Arc::new(DirectReads(b.build())),
        false => b.build(),
    };

    let efs = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/mm",
            image,
            Arc::clone(&mm) as Arc<dyn FileContentHost>,
            ExtentFsConfig::default(),
        )
        .unwrap();

    let fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/mm/mapped.bin",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    let fc = env
        .vfs
        .file_content_for_fd(&env.thread, &env.fds, fd)
        .unwrap()
        .expect("ExtentFs regular file must expose Handle<FileContent>");

    let as_h = mm.create_address_space(&env.thread).unwrap();
    let pspace = mm.platform_space(as_h).unwrap();

    let rw = Prot(Prot::READ.0 | Prot::WRITE.0);
    let shared_va = mm
        .mmap_file(&env.thread, as_h, 0, 3 * PAGE_U64, rw, MAP_SHARED, fc, 0)
        .unwrap();
    let priv_va = mm
        .mmap_file(&env.thread, as_h, 0, 3 * PAGE_U64, rw, MAP_PRIVATE, fc, 0)
        .unwrap();

    let pread_all = || {
        let mut buf = vec![0u8; 4 * PAGE_SIZE];
        let n = env
            .vfs
            .pread(&env.thread, &env.fds, fd, 0, &mut buf)
            .unwrap();
        buf.truncate(n);
        buf
    };
    assert_eq!(pread_all(), initial);
    let cached = mm.file_content_info(fc).unwrap().cached_pages;
    assert_eq!(
        cached == 0,
        direct,
        "direct reads leave the page cache alone"
    );

    // 1. Read fault on MAP_SHARED page 0 reads base image lazily with 0 copy-ups.
    mm.handle_fault(as_h, shared_va, Access::READ).unwrap();
    let mut page0 = [0u8; 16];
    mm.copy_in(as_h, shared_va, &mut page0).unwrap();
    assert!(page0.iter().all(|&x| x == 0x11));
    assert_eq!(efs.stats().data_extents_copied_up, 0);

    // 2. Private write fault on MAP_PRIVATE page 0 COW-isolates it.
    mm.handle_fault(as_h, priv_va, Access::WRITE).unwrap();
    mm.copy_out(as_h, priv_va, &[0x99; 16]).unwrap();

    // 3. Shared write via MAP_SHARED on page 1 -> visible to Vfs::pread!
    mm.handle_fault(as_h, shared_va + PAGE_U64, Access::WRITE)
        .unwrap();
    mm.copy_out(as_h, shared_va + PAGE_U64, &[0x55; 16])
        .unwrap();
    let mut pread_buf = [0u8; 16];
    env.vfs
        .pread(&env.thread, &env.fds, fd, PAGE_U64, &mut pread_buf)
        .unwrap();
    assert!(pread_buf.iter().all(|&x| x == 0x55));
    let mut want = initial.clone();
    want[PAGE_SIZE..PAGE_SIZE + 16].fill(0x55);
    assert_eq!(pread_all(), want, "MAP_SHARED store visible to read");

    // 4. Vfs::pwrite into page 0 -> triggers extent copy-up while PRESERVING MAP_SHARED's
    //    dirty page 1 AND synchronously invalidating/updating MAP_SHARED page 0!
    env.vfs
        .pwrite(&env.thread, &env.fds, fd, 0, &[0x77; 16])
        .unwrap();
    assert_eq!(efs.stats().data_extents_copied_up, 1);

    // MAP_SHARED sees page 0 = 0x77 AND page 1 STILL = 0x55!
    mm.handle_fault(as_h, shared_va, Access::READ).unwrap();
    mm.copy_in(as_h, shared_va, &mut page0).unwrap();
    assert!(page0.iter().all(|&x| x == 0x77));
    mm.handle_fault(as_h, shared_va + PAGE_U64, Access::READ)
        .unwrap();
    let mut page1 = [0u8; 16];
    mm.copy_in(as_h, shared_va + PAGE_U64, &mut page1).unwrap();
    assert!(page1.iter().all(|&x| x == 0x55));
    // MAP_PRIVATE page 0 remained isolated at 0x99.
    let mut priv_p0 = [0u8; 16];
    mm.copy_in(as_h, priv_va, &mut priv_p0).unwrap();
    assert!(priv_p0.iter().all(|&x| x == 0x99));

    // 5. Fault page 2, then Vfs::truncate down to 1 page -> synchronous PTE unmap + SIGBUS!
    mm.handle_fault(as_h, shared_va + 2 * PAGE_U64, Access::READ)
        .unwrap();
    assert!(
        platform
            .lookup_page(pspace, shared_va + 2 * PAGE_U64)
            .is_some()
    );

    env.vfs
        .truncate(&env.thread, env.fs_ctx, b"/mm/mapped.bin", PAGE_U64)
        .unwrap();
    assert_eq!(
        env.vfs.fstat(&env.thread, &env.fds, fd).unwrap().size,
        PAGE_U64
    );
    want[..16].fill(0x77);
    assert_eq!(pread_all(), want[..PAGE_SIZE]);
    assert!(
        platform
            .lookup_page(pspace, shared_va + 2 * PAGE_U64)
            .is_none(),
        "truncate MUST synchronously unmap PTEs past new EOF"
    );
    let fault_err = mm
        .handle_fault(as_h, shared_va + 2 * PAGE_U64, Access::READ)
        .unwrap_err();
    assert!(
        matches!(fault_err, FaultError::SigBus { .. }),
        "expected SIGBUS past truncated EOF, got {fault_err:?}"
    );

    // 6. Newly created overlay file (`O_CREAT`) ALSO exposes a real Handle<FileContent>!
    let fd_new = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/mm/fresh.bin",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap();
    env.vfs
        .write(&env.thread, &env.fds, fd_new, &[0xCC; PAGE_SIZE])
        .unwrap();
    let fc_new = env
        .vfs
        .file_content_for_fd(&env.thread, &env.fds, fd_new)
        .unwrap()
        .expect("O_CREAT overlay file must have Handle<FileContent>");
    let fresh_va = mm
        .mmap_file(&env.thread, as_h, 0, PAGE_U64, rw, MAP_SHARED, fc_new, 0)
        .unwrap();
    mm.handle_fault(as_h, fresh_va, Access::READ).unwrap();
    let mut fresh_bytes = [0u8; 8];
    mm.copy_in(as_h, fresh_va, &mut fresh_bytes).unwrap();
    assert!(fresh_bytes.iter().all(|&x| x == 0xCC));

    // Clean teardown.
    env.vfs.close(&env.thread, &env.fds, fd_new).unwrap();
    env.vfs.close(&env.thread, &env.fds, fd).unwrap();
    mm.destroy_address_space(&env.thread, as_h).unwrap();
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn extentfs_multi_image_side_by_side_hazard_a_f7_1() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/img_a", 0o755)
        .unwrap();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/img_b", 0o755)
        .unwrap();

    // Both images intentionally allocate identical image-local inode IDs: 1 (root), 2, 3!
    let mut ba = MemoryImageBuilder::new();
    let ino_a2 = ba.add_file(1, b"id.txt", 0o644, b"image-A-file-2");
    let ino_a3 = ba.add_file(1, b"only_a.txt", 0o644, b"only-in-A");

    let mut bb = MemoryImageBuilder::new();
    let ino_b2 = bb.add_file(1, b"id.txt", 0o644, b"image-B-file-2");
    let ino_b3 = bb.add_file(1, b"only_b.txt", 0o644, b"only-in-B");

    assert_eq!(ino_a2, ino_b2);
    assert_eq!(ino_a3, ino_b3);

    let host = new_standalone_host();
    let efs_a = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/img_a",
            ba.build(),
            Arc::clone(&host) as Arc<dyn FileContentHost>,
            ExtentFsConfig::default(),
        )
        .unwrap();
    let efs_b = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/img_b",
            bb.build(),
            host,
            ExtentFsConfig::default(),
        )
        .unwrap();

    // Distinct `st_dev` per mount, identical image-local `st_ino` without any collision!
    let sta = env
        .vfs
        .stat(&env.thread, env.fs_ctx, b"/img_a/id.txt")
        .unwrap();
    let stb = env
        .vfs
        .stat(&env.thread, env.fs_ctx, b"/img_b/id.txt")
        .unwrap();
    assert_ne!(sta.dev, stb.dev);
    assert_eq!(sta.ino, stb.ino);
    assert_eq!(
        env.read_to_string(b"/img_a/id.txt").unwrap(),
        "image-A-file-2"
    );
    assert_eq!(
        env.read_to_string(b"/img_b/id.txt").unwrap(),
        "image-B-file-2"
    );

    // Mutate and whiteout inside `/img_a` -> `/img_b` stays 100% untouched!
    env.write_all(b"/img_a/id.txt", b"mutated-A").unwrap();
    env.vfs
        .unlink(&env.thread, env.fs_ctx, b"/img_a/only_a.txt")
        .unwrap();
    assert_eq!(efs_a.stats().data_extents_copied_up, 1);
    assert_eq!(efs_a.stats().whiteouts_created, 1);
    assert_eq!(efs_b.stats().data_extents_copied_up, 0);
    assert_eq!(efs_b.stats().whiteouts_created, 0);
    assert_eq!(
        env.read_to_string(b"/img_b/id.txt").unwrap(),
        "image-B-file-2"
    );
    assert_eq!(
        env.read_to_string(b"/img_b/only_b.txt").unwrap(),
        "only-in-B"
    );

    // Cleanly umount `/img_a` while `/img_b` continues working normally.
    env.vfs
        .umount_at(&env.thread, env.fs_ctx, b"/img_a")
        .unwrap();
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/img_a/id.txt")
            .unwrap_err(),
        Errno::ENOENT
    );
    assert_eq!(
        env.read_to_string(b"/img_b/id.txt").unwrap(),
        "image-B-file-2"
    );
}

#[test]
fn extentfs_dentry_eviction_and_cold_rewalk() {
    let mut env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/evict", 0o755)
        .unwrap();

    let mut b = MemoryImageBuilder::new();
    for i in 0..40u32 {
        let name = format!("f{i:02}.txt");
        let body = format!("payload-{i:02}");
        b.add_file(1, name.as_bytes(), 0o644, body.as_bytes());
    }

    let efs = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/evict",
            b.build(),
            new_standalone_host(),
            ExtentFsConfig {
                budget: FsBudget {
                    max_dentries: Some(12),
                    max_bytes: None,
                },
                ..ExtentFsConfig::default()
            },
        )
        .unwrap();

    // Warm all 40 base dentries.
    for i in 0..40u32 {
        let path = format!("/evict/f{i:02}.txt");
        assert_eq!(
            env.read_to_string(path.as_bytes()).unwrap(),
            format!("payload-{i:02}")
        );
    }
    // Dirty f00 (data copy-up) and f01 (metadata copy-up).
    env.write_all(b"/evict/f00.txt", b"dirty-00!!").unwrap();
    env.vfs
        .chmod(&env.thread, env.fs_ctx, b"/evict/f01.txt", 0o600)
        .unwrap();

    let live_before = efs.filesystem().memory_stats().dentry_live_rows;
    assert!(live_before >= 40);

    let report = efs.filesystem().evict_to_budget(&mut env.thread);
    assert!(
        report.evicted_dentries > 0,
        "cold clean base dentries must be evicted"
    );
    assert!(efs.filesystem().memory_stats().dentry_live_rows <= 16);

    // Cold re-walk re-materializes evicted base files cleanly, and dirty overlay state survives!
    assert_eq!(env.read_to_string(b"/evict/f39.txt").unwrap(), "payload-39");
    assert_eq!(env.read_to_string(b"/evict/f00.txt").unwrap(), "dirty-00!!");
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/evict/f01.txt")
            .unwrap()
            .mode
            & S_ALLPERMS,
        0o600
    );
}

// ---------------------------------------------------------------------------
// W2: ProcFs & SysFs tests
// ---------------------------------------------------------------------------
#[test]
fn extentfs_edge_cases_o_trunc_o_append_cross_extent_sparse_write_and_hardlink_unlink() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/edge", 0o755)
        .unwrap();

    const EXT: u64 = 64 * 1024;
    let mut b = MemoryImageBuilder::new();
    // 1. Multi-extent file (3 x 64 KiB extents) for cross-extent write + O_APPEND.
    let b0 = b.add_blob(vec![0x11; EXT as usize]);
    let b1 = b.add_blob(vec![0x22; EXT as usize]);
    let b2 = b.add_blob(vec![0x33; EXT as usize]);
    b.add_file_with_extents(
        1,
        b"multi.bin",
        0o644,
        3 * EXT,
        vec![
            ImageExtentDesc {
                file_offset: 0,
                len: EXT,
                blob_id: b0,
                blob_offset: 0,
            },
            ImageExtentDesc {
                file_offset: EXT,
                len: EXT,
                blob_id: b1,
                blob_offset: 0,
            },
            ImageExtentDesc {
                file_offset: 2 * EXT,
                len: EXT,
                blob_id: b2,
                blob_offset: 0,
            },
        ],
    );
    // 2. Sparse file: 4 KiB @ 0, 60 KiB hole, 4 KiB @ 64 KiB.
    let s0 = b.add_blob(vec![0xAA; PAGE_SIZE]);
    let s1 = b.add_blob(vec![0xBB; PAGE_SIZE]);
    b.add_file_with_extents(
        1,
        b"hole.bin",
        0o644,
        EXT + PAGE_U64,
        vec![
            ImageExtentDesc {
                file_offset: 0,
                len: PAGE_U64,
                blob_id: s0,
                blob_offset: 0,
            },
            ImageExtentDesc {
                file_offset: EXT,
                len: PAGE_U64,
                blob_id: s1,
                blob_offset: 0,
            },
        ],
    );
    // 3. File to open with O_TRUNC.
    b.add_file(
        1,
        b"trunc.txt",
        0o644,
        b"old base content that disappears on O_TRUNC",
    );
    // 4. Hardlinked base pair (`h1` and `h2` share inode, nlink = 2).
    let hl_ino = b.add_file(1, b"h1.txt", 0o644, b"shared-hardlink");
    b.add_hardlink(1, b"h2.txt", hl_ino);
    // 5. Base file to overwrite via rename from overlay file, then unlink -> must NOT resurrect.
    b.add_file(1, b"target.txt", 0o644, b"original-target");

    let efs = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/edge",
            b.build(),
            new_standalone_host(),
            ExtentFsConfig {
                max_copyup_extent_size: EXT,
                ..ExtentFsConfig::default()
            },
        )
        .unwrap();

    // (a) Writing purely inside a sparse hole copies up ZERO base extents!
    let fd_hole = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/edge/hole.bin",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    env.vfs
        .pwrite(
            &env.thread,
            &env.fds,
            fd_hole,
            4 * PAGE_U64,
            &[0x55; PAGE_SIZE],
        )
        .unwrap();
    assert_eq!(efs.stats().data_extents_copied_up, 0);
    let hole_data = env.read_all(b"/edge/hole.bin").unwrap();
    assert!(hole_data[..PAGE_SIZE].iter().all(|&x| x == 0xAA));
    assert!(hole_data[PAGE_SIZE..4 * PAGE_SIZE].iter().all(|&x| x == 0));
    assert!(
        hole_data[4 * PAGE_SIZE..5 * PAGE_SIZE]
            .iter()
            .all(|&x| x == 0x55)
    );
    assert!(
        hole_data[5 * PAGE_SIZE..EXT as usize]
            .iter()
            .all(|&x| x == 0)
    );
    assert!(hole_data[EXT as usize..].iter().all(|&x| x == 0xBB));
    env.vfs.close(&env.thread, &env.fds, fd_hole).unwrap();

    // (b) Cross-extent write straddling boundary between extent 0 and extent 1 copies up EXACTLY 2 extents!
    let fd_multi = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/edge/multi.bin",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    env.vfs
        .pwrite(&env.thread, &env.fds, fd_multi, EXT - 512, &[0xEE; 1024])
        .unwrap();
    assert_eq!(efs.stats().data_extents_copied_up, 2);
    assert_eq!(efs.stats().data_bytes_copied_up, 2 * EXT);
    // O_APPEND writes at EOF without touching extent 2 (still only 2 copied-up extents!).
    // A separate descriptor: Linux `pwrite` on an `O_APPEND` file also appends.
    let fd_append = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/edge/multi.bin",
            OpenFlags::WRONLY | OpenFlags::APPEND,
            0,
        )
        .unwrap();
    env.vfs
        .write(&env.thread, &env.fds, fd_append, b"appended-tail")
        .unwrap();
    env.vfs.close(&env.thread, &env.fds, fd_append).unwrap();
    assert_eq!(efs.stats().data_extents_copied_up, 2);
    let mut tail = [0u8; 13];
    env.vfs
        .pread(&env.thread, &env.fds, fd_multi, 3 * EXT, &mut tail)
        .unwrap();
    assert_eq!(&tail, b"appended-tail");
    env.vfs.close(&env.thread, &env.fds, fd_multi).unwrap();

    // (c) Open base file with O_TRUNC truncates to 0 without copying up old base extent!
    let copied_before = efs.stats().data_extents_copied_up;
    let fd_tr = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/edge/trunc.txt",
            OpenFlags::RDWR | OpenFlags::TRUNC,
            0,
        )
        .unwrap();
    assert_eq!(env.vfs.fstat(&env.thread, &env.fds, fd_tr).unwrap().size, 0);
    env.vfs.write(&env.thread, &env.fds, fd_tr, b"new").unwrap();
    env.vfs.close(&env.thread, &env.fds, fd_tr).unwrap();
    assert_eq!(env.read_to_string(b"/edge/trunc.txt").unwrap(), "new");
    assert_eq!(efs.stats().data_extents_copied_up, copied_before);

    // (d) Unlink h1 BEFORE h2 was ever looked up -> h2 MUST observe nlink == 1!
    env.vfs
        .unlink(&env.thread, env.fs_ctx, b"/edge/h1.txt")
        .unwrap();
    let st_h2 = env
        .vfs
        .stat(&env.thread, env.fs_ctx, b"/edge/h2.txt")
        .unwrap();
    assert_eq!(st_h2.nlink, 1);
    assert_eq!(
        env.read_to_string(b"/edge/h2.txt").unwrap(),
        "shared-hardlink"
    );

    // (e) Rename overlay file over base `target.txt`, then unlink -> base `target.txt` stays gone!
    let fd_ov = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/edge/replacement.txt",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap();
    env.vfs
        .write(&env.thread, &env.fds, fd_ov, b"new-target")
        .unwrap();
    env.vfs.close(&env.thread, &env.fds, fd_ov).unwrap();
    env.vfs
        .rename(
            &env.thread,
            env.fs_ctx,
            b"/edge/replacement.txt",
            b"/edge/target.txt",
            0,
        )
        .unwrap();
    assert_eq!(
        env.read_to_string(b"/edge/target.txt").unwrap(),
        "new-target"
    );
    env.vfs
        .unlink(&env.thread, env.fs_ctx, b"/edge/target.txt")
        .unwrap();
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/edge/target.txt")
            .unwrap_err(),
        Errno::ENOENT
    );
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn m2_concurrent_stress_extentfs_copyup_and_procfs_pid_churn() {
    let mut env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/c_img", 0o755)
        .unwrap();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/proc", 0o555)
        .unwrap();

    const EXT: u64 = 64 * 1024;
    let mut b = MemoryImageBuilder::new();
    let mut exts = Vec::new();
    for i in 0..8u64 {
        let blob = b.add_blob(vec![(i as u8) + 1; EXT as usize]);
        exts.push(ImageExtentDesc {
            file_offset: i * EXT,
            len: EXT,
            blob_id: blob,
            blob_offset: 0,
        });
    }
    b.add_file_with_extents(1, b"shared.bin", 0o644, 8 * EXT, exts);

    let efs = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/c_img",
            b.build(),
            new_standalone_host(),
            ExtentFsConfig {
                max_copyup_extent_size: EXT,
                ..ExtentFsConfig::default()
            },
        )
        .unwrap();
    let procfs = env
        .vfs
        .mount_procfs(
            &env.thread,
            env.fs_ctx,
            b"/proc",
            ProcFsConfig {
                num_cpus: 4,
                max_cached_dentries: 48,
                ..ProcFsConfig::default()
            },
        )
        .unwrap();

    let init = env
        .tasks
        .spawn_init_process(&env.thread, TaskHandleSet::default())
        .unwrap();

    // 4 worker threads concurrently writing distinct 4 KiB slices inside the SAME extent #3
    // + reading `/proc/mounts` and `/proc/1/stat` while main thread churns child PIDs!
    let mut handles = Vec::new();
    for tid_idx in 0..4u64 {
        let vfs = Arc::clone(&env.vfs);
        let q = Arc::clone(&env.quiescence);
        let fs_ctx = env.fs_ctx;
        handles.push(thread::spawn(move || {
            let thr = q.register();
            let fds = FdTable::new(128);
            let fd = vfs
                .open(&thr, fs_ctx, &fds, b"/c_img/shared.bin", OpenFlags::RDWR, 0)
                .unwrap();
            let off = 3 * EXT + tid_idx * PAGE_U64;
            let marker = 0xA0 + tid_idx as u8;
            let payload = vec![marker; PAGE_SIZE];
            vfs.pwrite(&thr, &fds, fd, off, &payload).unwrap();

            let mut verify = vec![0u8; PAGE_SIZE];
            vfs.pread(&thr, &fds, fd, off, &mut verify).unwrap();
            assert!(verify.iter().all(|&x| x == marker));
            vfs.close(&thr, &fds, fd).unwrap();

            // Also concurrently read `/proc` while main thread forks & reaps children!
            for _ in 0..30 {
                let pfd = vfs
                    .open(&thr, fs_ctx, &fds, b"/proc/1/stat", OpenFlags::RDONLY, 0)
                    .unwrap();
                let mut buf = [0u8; 256];
                let n = vfs.read(&thr, &fds, pfd, &mut buf).unwrap();
                assert!(n > 0);
                vfs.close(&thr, &fds, pfd).unwrap();

                let mfd = vfs
                    .open(&thr, fs_ctx, &fds, b"/proc/mounts", OpenFlags::RDONLY, 0)
                    .unwrap();
                let n2 = vfs.read(&thr, &fds, mfd, &mut buf).unwrap();
                assert!(n2 > 0);
                vfs.close(&thr, &fds, mfd).unwrap();
            }
            assert_eq!(held_lock_count(), 0);
        }));
    }

    let mut deferred = DeferredList::new();
    for _ in 0..40 {
        let child = env
            .tasks
            .fork_process(&init.owner, ForkOptions::default(), &env.thread)
            .unwrap();
        let pid = child.tgid;
        let _ = env.read_to_string(format!("/proc/{pid}/stat").as_bytes());
        let _ = env
            .tasks
            .exit_task_with_status(child.owner, ExitStatus::Normal(0), &env.thread);
        let _ = env.tasks.wait_for_child(
            &init.owner,
            pid as i32,
            WNOHANG,
            &mut env.thread,
            &mut deferred,
        );
    }

    for h in handles {
        h.join().unwrap();
    }

    // All 4 concurrent writers hit extent #3 -> EXACTLY 1 extent copied up, zero double copy-up!
    assert_eq!(efs.stats().data_extents_copied_up, 1);
    assert_eq!(efs.stats().data_bytes_copied_up, EXT);

    // Verify all 4 non-overlapping 4 KiB regions inside extent #3 survived intact + untouched extent #0!
    let fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/c_img/shared.bin",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    let mut page = [0u8; PAGE_SIZE];
    for tid_idx in 0..4u64 {
        env.vfs
            .pread(
                &env.thread,
                &env.fds,
                fd,
                3 * EXT + tid_idx * PAGE_U64,
                &mut page,
            )
            .unwrap();
        assert!(page.iter().all(|&x| x == 0xA0 + tid_idx as u8));
    }
    env.vfs
        .pread(&env.thread, &env.fds, fd, 0, &mut page)
        .unwrap();
    assert!(page.iter().all(|&x| x == 1));
    env.vfs.close(&env.thread, &env.fds, fd).unwrap();

    procfs.reclaim_stale(&mut env.thread);
    assert!(procfs.filesystem().memory_stats().dentry_live_rows <= 64);
    assert_eq!(held_lock_count(), 0);
}
