use rvisor_kernel_fs::FileOps;

use super::super::state::CachedEntryMeta;
use super::*;

struct UnitLatch {
    ready: Mutex<bool>,
    cv: std::sync::Condvar,
}

impl UnitLatch {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            ready: Mutex::new(false),
            cv: std::sync::Condvar::new(),
        })
    }

    fn signal(&self) {
        let mut g = self.ready.lock().unwrap_or_else(|e| e.into_inner());
        *g = true;
        self.cv.notify_all();
    }

    fn wait(&self, what: &str) {
        let timeout = std::time::Duration::from_secs(10);
        let deadline = std::time::Instant::now() + timeout;
        let mut g = self.ready.lock().unwrap_or_else(|e| e.into_inner());
        while !*g {
            let rem = deadline.saturating_duration_since(std::time::Instant::now());
            if rem.is_zero() {
                panic!("timed out after {timeout:?} waiting for {what}");
            }
            let (guard, res) = self
                .cv
                .wait_timeout(g, rem)
                .unwrap_or_else(|e| e.into_inner());
            g = guard;
            if res.timed_out() && !*g {
                panic!("timed out after {timeout:?} waiting for {what}");
            }
        }
    }
}

struct UnitThreadGuard<T, F: FnOnce()> {
    handle: Option<std::thread::JoinHandle<T>>,
    on_drop: Option<F>,
}

impl<T, F: FnOnce()> UnitThreadGuard<T, F> {
    fn new(handle: std::thread::JoinHandle<T>, on_drop: F) -> Self {
        Self {
            handle: Some(handle),
            on_drop: Some(on_drop),
        }
    }

    fn join(mut self) -> T {
        if let Some(f) = self.on_drop.take() {
            f();
        }
        self.handle
            .take()
            .expect("thread handle present")
            .join()
            .expect("worker thread must not panic")
    }
}

impl<T, F: FnOnce()> Drop for UnitThreadGuard<T, F> {
    fn drop(&mut self) {
        if let Some(f) = self.on_drop.take() {
            f();
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

struct UnitVfsMount {
    domain: Arc<QuiescenceDomain>,
    vfs: Arc<Vfs>,
    _root_mem: rvisor_kernel_fs::MemFs,
    ctx: Handle<FsContext>,
    fds: Arc<rvisor_kernel_fs::FdTable>,
    handle: VolumeFsHandle,
}

fn make_unit_vfs_mount(
    transport: Arc<UnitMockTransport>,
    blobs: Arc<UnitBlobs>,
    job_id: JobId,
) -> UnitVfsMount {
    ensure_unit_host();
    let domain = QuiescenceDomain::new();
    let thread = domain.register();
    let vfs = Vfs::new(Arc::clone(&domain)).unwrap();
    let root_mem =
        rvisor_kernel_fs::MemFs::new(Arc::clone(&domain), &thread, Arc::clone(vfs.mem_store()))
            .unwrap();
    vfs.mount_root(&thread, root_mem.filesystem(), MountFlags::EMPTY)
        .unwrap();
    let ctx = vfs.create_root_fs_context(&thread, 0o022).unwrap();
    let fds = rvisor_kernel_fs::FdTable::with_default_limit();
    vfs.mkdir(&thread, ctx, b"/vol", 0o755).unwrap();
    let mount = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(501, job_id, PlacementEpoch(1)),
            transport,
            Arc::clone(&blobs),
            blobs,
        )
        .unwrap(),
    );
    let handle = VolumeFs::mount_shared_at(
        &vfs,
        &thread,
        ctx,
        b"/vol",
        mount,
        MountFlags::EMPTY,
        VolumeFsConfig::compact(),
        VolumeFsRegistry::new(),
    )
    .unwrap();
    UnitVfsMount {
        domain,
        vfs,
        _root_mem: root_mem,
        ctx,
        fds,
        handle,
    }
}

#[derive(Clone, Copy)]
enum RevalidateFreeWindow {
    /// Free `h_old` after `lookup_with_thread` and before `register_or_get_inode` commits.
    BeforeCommit,
    /// Free `h_old` after `register_or_get_inode` commits and before `on_inode_materialized`.
    AfterCommitBeforeMaterialized,
}

fn run_threaded_revalidate_purge_regular_file(window: RevalidateFreeWindow, job_base: u64) {
    let transport = UnitMockTransport::new();
    let blobs = UnitBlobs::new();
    let sb_a = make_unit_vfs_mount(
        Arc::clone(&transport),
        Arc::clone(&blobs),
        JobId::new(1, job_base),
    );
    let sb_b = make_unit_vfs_mount(
        Arc::clone(&transport),
        Arc::clone(&blobs),
        JobId::new(1, job_base + 1),
    );
    let thread_a = sb_a.domain.register();
    let thread_b = sb_b.domain.register();

    // Create `/vol/file.txt` on mount A and keep an open FD pinning `h_old`.
    let fd_old = sb_a
        .vfs
        .open(
            &thread_a,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/file.txt",
            FsOpenFlags::CREAT | FsOpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    assert_eq!(
        sb_a.vfs.write(&thread_a, &sb_a.fds, fd_old, b"v1").unwrap(),
        2
    );
    let st_old = sb_a.vfs.fstat(&thread_a, &sb_a.fds, fd_old).unwrap();
    let ino = st_old.ino;
    sb_a.handle.sync_file(ino).unwrap();

    // Mount B modifies `/vol/file.txt` in place (bumping size & mtime).
    let updated = b"v2-updated-payload";
    let fd_b = sb_b
        .vfs
        .open(
            &thread_b,
            sb_b.ctx,
            &sb_b.fds,
            b"/vol/file.txt",
            FsOpenFlags::RDWR | FsOpenFlags::TRUNC,
            0,
        )
        .unwrap();
    assert_eq!(
        sb_b.vfs.write(&thread_b, &sb_b.fds, fd_b, updated).unwrap(),
        updated.len()
    );
    sb_b.vfs.close(&thread_b, &sb_b.fds, fd_b).unwrap();

    let hit_between = UnitLatch::new();
    let release_walker = UnitLatch::new();
    let fired = Arc::new(AtomicBool::new(false));
    let hook_slot = match window {
        RevalidateFreeWindow::BeforeCommit => &sb_a.handle.volume_fs().state.after_lookup_hook,
        RevalidateFreeWindow::AfterCommitBeforeMaterialized => {
            &sb_a.handle.volume_fs().state.on_lookup_complete_hook
        }
    };
    {
        let hit = Arc::clone(&hit_between);
        let rel = Arc::clone(&release_walker);
        let fired = Arc::clone(&fired);
        *hook_slot.lock().unwrap() = Some(Arc::new(move |looked_ino| {
            if looked_ino == ino && !fired.swap(true, Ordering::AcqRel) {
                hit.signal();
                rel.wait("main thread to drop fd_old in revalidate window");
            }
        }));
    }

    let domain_w = Arc::clone(&sb_a.domain);
    let vfs_w = Arc::clone(&sb_a.vfs);
    let ctx_w = sb_a.ctx;
    let walker = UnitThreadGuard::new(
        std::thread::spawn(move || {
            let t = domain_w.register();
            vfs_w.stat(&t, ctx_w, b"/vol/file.txt")
        }),
        {
            let rel = Arc::clone(&release_walker);
            move || rel.signal()
        },
    );

    hit_between.wait("walker to reach revalidate hook");
    sb_a.vfs.close(&thread_a, &sb_a.fds, fd_old).unwrap();
    let st_new = walker.join().expect("walker stat must succeed");
    *hook_slot.lock().unwrap() = None;
    assert_eq!(st_new.ino, ino);
    assert_eq!(st_new.size, updated.len() as u64);

    // Verify all tables hold `h_new` and `open` + `read` on `h_new` resolve cleanly.
    {
        let guard = sb_a.handle.volume_fs().state.table.read().unwrap();
        let meta = guard
            .entry_meta
            .get(&ino)
            .expect("entry_meta must hold newly materialized h_new");
        assert!(meta.inode.is_some());
        assert_eq!(meta.attr.size, updated.len() as u64);
        assert_eq!(guard.vfs_to_vol.get(&ino), Some(&ino));
        assert_eq!(guard.vol_to_vfs.get(&ino), Some(&vec![ino]));
        assert_eq!(guard.live_vol_inodes.get(&ino).map(HashMap::len), Some(1));
        let bid = *guard
            .vol_to_backend
            .get(&ino)
            .expect("vol_to_backend must remain populated for h_new");
        assert_eq!(guard.backend_to_vol.get(&bid), Some(&ino));
    }

    let rfd = sb_a
        .vfs
        .open(
            &thread_a,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/file.txt",
            FsOpenFlags::RDONLY,
            0,
        )
        .expect("open on newly materialized h_new must succeed (backend_to_vol intact)");
    let mut buf = vec![0u8; 64];
    let n = sb_a.vfs.read(&thread_a, &sb_a.fds, rfd, &mut buf).unwrap();
    assert_eq!(&buf[..n], updated);
    sb_a.vfs.close(&thread_a, &sb_a.fds, rfd).unwrap();

    sb_a.vfs
        .unlink(&thread_a, sb_a.ctx, b"/vol/file.txt")
        .unwrap();
    assert!(
        !sb_a.handle.volume_fs().debug_has_inode_bookkeeping(ino),
        "unlinking h_new must leave zero bookkeeping: {:?}",
        sb_a.handle.volume_fs().debug_table_counts()
    );
    assert_eq!(
        sb_a.handle.volume_fs().debug_table_counts(),
        (0, 1, 1, 0, 0, 0)
    );
    assert_eq!(sb_a.handle.volume_fs().debug_pending_lookup_count(), 0);
}

fn run_threaded_revalidate_purge_symlink_in_dir(window: RevalidateFreeWindow, job_base: u64) {
    let transport = UnitMockTransport::new();
    let blobs = UnitBlobs::new();
    let sb_a = make_unit_vfs_mount(
        Arc::clone(&transport),
        Arc::clone(&blobs),
        JobId::new(1, job_base),
    );
    let sb_b = make_unit_vfs_mount(
        Arc::clone(&transport),
        Arc::clone(&blobs),
        JobId::new(1, job_base + 1),
    );
    let thread_a = sb_a.domain.register();
    let thread_b = sb_b.domain.register();

    // Create `/vol/dir` on mount A and hold an open dirfd pinning `h_old`.
    sb_a.vfs
        .mkdir(&thread_a, sb_a.ctx, b"/vol/dir", 0o755)
        .unwrap();
    let dir_fd = sb_a
        .vfs
        .open(
            &thread_a,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/dir",
            FsOpenFlags::RDONLY | FsOpenFlags::DIRECTORY,
            0,
        )
        .unwrap();
    let dir_ino = sb_a.vfs.fstat(&thread_a, &sb_a.fds, dir_fd).unwrap().ino;

    // Mount B creates a file under `/vol/dir`, and mount A's next lookup of the directory
    // fails once; the failed lookup is what makes mount A's cached `/vol/dir` stale.
    let rfd = sb_b
        .vfs
        .open(
            &thread_b,
            sb_b.ctx,
            &sb_b.fds,
            b"/vol/dir/remote.txt",
            FsOpenFlags::CREAT | FsOpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_b.vfs.close(&thread_b, &sb_b.fds, rfd).unwrap();
    transport.fail_next_lookup_of(dir_ino);

    let hit_between = UnitLatch::new();
    let release_walker = UnitLatch::new();
    let fired = Arc::new(AtomicBool::new(false));
    let hook_slot = match window {
        RevalidateFreeWindow::BeforeCommit => &sb_a.handle.volume_fs().state.after_lookup_hook,
        RevalidateFreeWindow::AfterCommitBeforeMaterialized => {
            &sb_a.handle.volume_fs().state.on_lookup_complete_hook
        }
    };
    {
        let hit = Arc::clone(&hit_between);
        let rel = Arc::clone(&release_walker);
        let fired = Arc::clone(&fired);
        *hook_slot.lock().unwrap() = Some(Arc::new(move |looked_ino| {
            if looked_ino == dir_ino && !fired.swap(true, Ordering::AcqRel) {
                hit.signal();
                rel.wait("main thread to close dir_fd in revalidate window");
            }
        }));
    }

    let domain_w = Arc::clone(&sb_a.domain);
    let vfs_w = Arc::clone(&sb_a.vfs);
    let ctx_w = sb_a.ctx;
    let walker = UnitThreadGuard::new(
        std::thread::spawn(move || {
            let t = domain_w.register();
            vfs_w.symlink(&t, ctx_w, b"target-val", b"/vol/dir/sym")
        }),
        {
            let rel = Arc::clone(&release_walker);
            move || rel.signal()
        },
    );

    hit_between.wait("walker to reach revalidate hook");
    sb_a.vfs.close(&thread_a, &sb_a.fds, dir_fd).unwrap();
    walker
        .join()
        .expect("symlink under re-materialized /vol/dir must succeed");
    *hook_slot.lock().unwrap() = None;

    // On the next lookup of `/vol/dir/sym`, `revalidate(dir_ino)` must return `true`
    // so `d_new` is NOT purged and the cached symlink survives.
    let sym_st = sb_a
        .vfs
        .lstat(&thread_a, sb_a.ctx, b"/vol/dir/sym")
        .expect("symlink under re-materialized directory must survive next lookup");
    assert_eq!(sym_st.mode & rvisor_kernel_fs::S_IFMT, S_IFLNK);
    assert_eq!(
        sb_a.vfs
            .readlink(&thread_a, sb_a.ctx, b"/vol/dir/sym")
            .unwrap(),
        b"target-val"
    );

    // Clean up and verify zero bookkeeping leaks.
    sb_a.vfs
        .unlink(&thread_a, sb_a.ctx, b"/vol/dir/sym")
        .unwrap();
    sb_a.vfs
        .unlink(&thread_a, sb_a.ctx, b"/vol/dir/remote.txt")
        .unwrap();
    sb_a.vfs.rmdir(&thread_a, sb_a.ctx, b"/vol/dir").unwrap();
    assert!(!sb_a.handle.volume_fs().debug_has_inode_bookkeeping(dir_ino));
    assert_eq!(
        sb_a.handle.volume_fs().debug_table_counts(),
        (0, 1, 1, 0, 0, 0)
    );
    assert_eq!(sb_a.handle.volume_fs().debug_pending_lookup_count(), 0);
}

#[test]
fn threaded_revalidate_purge_old_free_before_materialized_preserves_regular_file_io_and_tables() {
    run_threaded_revalidate_purge_regular_file(RevalidateFreeWindow::BeforeCommit, 501);
}

#[test]
fn threaded_revalidate_purge_old_free_before_materialized_preserves_symlink_in_dir() {
    run_threaded_revalidate_purge_symlink_in_dir(RevalidateFreeWindow::BeforeCommit, 503);
}

#[test]
fn threaded_revalidate_purge_old_free_after_commit_before_materialized_preserves_regular_file_io_and_tables()
 {
    run_threaded_revalidate_purge_regular_file(
        RevalidateFreeWindow::AfterCommitBeforeMaterialized,
        505,
    );
}

#[test]
fn threaded_revalidate_purge_old_free_after_commit_before_materialized_preserves_symlink_in_dir() {
    run_threaded_revalidate_purge_symlink_in_dir(
        RevalidateFreeWindow::AfterCommitBeforeMaterialized,
        507,
    );
}

#[test]
fn pending_lookups_cleared_on_commit_discard_free_unlink_rename_replace_and_bounded() {
    let UnitBackingFixture {
        transport,
        mount,
        state,
        backing,
        quiescence,
        fs,
    } = make_unit_backing();
    let thread = quiescence.register();

    // 1. Accepted lookup: staged in `pending_lookups`, committed by
    //    `register_or_get_inode`, removed by `on_lookup_complete`, and
    //    `on_inode_materialized` leaves the committed owner intact.
    let attr_acc = mount.create(ROOT_INODE, "acc.txt", 0o644, 0, 0).unwrap();
    let (looked_acc, _) = backing
        .lookup_with_thread(&thread, ROOT_INODE, b"acc.txt")
        .unwrap()
        .unwrap();
    assert_eq!(looked_acc.ino, attr_acc.inode);
    let h_acc = alloc_inode_for_entry(&fs, &thread, &looked_acc);
    {
        let guard = state.table.read().unwrap();
        assert_eq!(guard.pending_lookups.len(), 1);
        assert!(
            !guard.entry_meta.contains_key(&attr_acc.inode),
            "lookup_with_thread must not write entry_meta before commit"
        );
        assert!(
            !guard.vfs_to_vol.contains_key(&attr_acc.inode),
            "lookup_with_thread must not write vfs_to_vol before commit"
        );
        assert!(
            !guard.backend_to_vol.contains_key(&looked_acc.backend_id),
            "lookup_with_thread must not write backend_to_vol before commit"
        );
        assert!(
            !guard.vol_to_backend.contains_key(&attr_acc.inode),
            "lookup_with_thread must not write vol_to_backend before commit"
        );
    }
    {
        let pin = thread.pin();
        assert!(
            backing
                .register_or_get_inode(&pin, &fs, attr_acc.inode, h_acc)
                .is_none()
        );
    }
    {
        let guard = state.table.read().unwrap();
        assert_eq!(
            guard.entry_meta.get(&attr_acc.inode).and_then(|m| m.inode),
            Some(h_acc),
            "register_or_get_inode must commit entry_meta before dentry insertion"
        );
        assert_eq!(
            guard.backend_to_vol.get(&looked_acc.backend_id),
            Some(&attr_acc.inode),
            "register_or_get_inode must commit backend_to_vol before dentry insertion"
        );
    }
    backing.on_lookup_complete(&thread, attr_acc.inode, looked_acc.file_kind);
    assert!(state.table.read().unwrap().pending_lookups.is_empty());
    backing.on_inode_materialized(attr_acc.inode, h_acc);
    backing.on_inode_free_with_thread(
        &thread,
        attr_acc.inode,
        h_acc,
        VOLUME_FILE_KIND,
        looked_acc.backend_id,
        1,
    );
    assert_no_bookkeeping_for(
        &state,
        attr_acc.inode,
        attr_acc.inode,
        looked_acc.backend_id,
    );

    // 2. Discarded lookups followed by `on_lookup_complete` and inode free (`nlink = 1`
    //    and `nlink = 0`).
    let h_disc1 = Handle::<Inode>::from_raw_parts(11, 1);
    let e_disc1 = create_live_regular(&backing, &thread, b"disc1.txt", h_disc1);
    let (l1, _) = backing
        .lookup_with_thread(&thread, ROOT_INODE, b"disc1.txt")
        .unwrap()
        .unwrap();
    assert_eq!(state.table.read().unwrap().pending_lookups.len(), 1);
    backing.on_lookup_complete(&thread, l1.ino, l1.file_kind);
    assert!(state.table.read().unwrap().pending_lookups.is_empty());
    backing.on_inode_free_with_thread(
        &thread,
        e_disc1.ino,
        h_disc1,
        VOLUME_FILE_KIND,
        e_disc1.backend_id,
        1,
    );
    assert_no_bookkeeping_for(&state, e_disc1.ino, e_disc1.ino, e_disc1.backend_id);

    let h_disc2 = Handle::<Inode>::from_raw_parts(12, 1);
    let e_disc2 = create_live_regular(&backing, &thread, b"disc2.txt", h_disc2);
    let (l2, _) = backing
        .lookup_with_thread(&thread, ROOT_INODE, b"disc2.txt")
        .unwrap()
        .unwrap();
    assert_eq!(state.table.read().unwrap().pending_lookups.len(), 1);
    backing.on_inode_free_with_thread(
        &thread,
        e_disc2.ino,
        h_disc2,
        VOLUME_FILE_KIND,
        e_disc2.backend_id,
        0,
    );
    backing.on_lookup_complete(&thread, l2.ino, l2.file_kind);
    assert_no_bookkeeping_for(&state, e_disc2.ino, e_disc2.ino, e_disc2.backend_id);

    // 3. Discarded lookup concurrent with `on_entry_removed` (unlink) is cleared by
    //    `on_lookup_complete`.
    let h_un = Handle::<Inode>::from_raw_parts(13, 1);
    let e_un = create_live_regular(&backing, &thread, b"unlinked.txt", h_un);
    let (l_un, _) = backing
        .lookup_with_thread(&thread, ROOT_INODE, b"unlinked.txt")
        .unwrap()
        .unwrap();
    assert_eq!(state.table.read().unwrap().pending_lookups.len(), 1);
    backing.on_entry_removed(ROOT_INODE, b"unlinked.txt", e_un.ino, false);
    backing.on_lookup_complete(&thread, l_un.ino, l_un.file_kind);
    assert!(state.table.read().unwrap().pending_lookups.is_empty());
    backing.on_inode_free_with_thread(
        &thread,
        e_un.ino,
        h_un,
        VOLUME_FILE_KIND,
        e_un.backend_id,
        0,
    );
    assert_no_bookkeeping_for(&state, e_un.ino, e_un.ino, e_un.backend_id);

    // 4. Discarded lookup concurrent with `on_entry_renamed`'s replaced branch
    //    (rename-replace) is cleared by `on_lookup_complete`.
    let h_src = Handle::<Inode>::from_raw_parts(14, 1);
    let h_dst = Handle::<Inode>::from_raw_parts(15, 1);
    let e_src = create_live_regular(&backing, &thread, b"src_r.txt", h_src);
    let e_dst = create_live_regular(&backing, &thread, b"dst_r.txt", h_dst);
    let (l_dst, _) = backing
        .lookup_with_thread(&thread, ROOT_INODE, b"dst_r.txt")
        .unwrap()
        .unwrap();
    assert!(
        state
            .table
            .read()
            .unwrap()
            .pending_lookups
            .contains_key(&e_dst.ino)
    );
    backing
        .rename_entry_in_backing(
            &thread,
            ROOT_INODE,
            b"src_r.txt",
            ROOT_INODE,
            b"dst_r.txt",
            0,
        )
        .unwrap();
    backing.on_entry_renamed(
        ROOT_INODE,
        b"src_r.txt",
        ROOT_INODE,
        b"dst_r.txt",
        e_src.ino,
        Some(e_dst.ino),
        false,
    );
    backing.on_lookup_complete(&thread, l_dst.ino, l_dst.file_kind);
    assert!(
        !state
            .table
            .read()
            .unwrap()
            .pending_lookups
            .contains_key(&e_dst.ino)
    );
    backing.on_inode_free_with_thread(
        &thread,
        e_dst.ino,
        h_dst,
        VOLUME_FILE_KIND,
        e_dst.backend_id,
        0,
    );
    backing.on_inode_free_with_thread(
        &thread,
        e_src.ino,
        h_src,
        VOLUME_FILE_KIND,
        e_src.backend_id,
        1,
    );
    assert_no_bookkeeping_for(&state, e_dst.ino, e_dst.ino, e_dst.backend_id);
    assert_no_bookkeeping_for(&state, e_src.ino, e_src.ino, e_src.backend_id);

    // 5. Discarded lookups for inodes with NO live handle and concurrent in-flight
    //    lookups on the same inode: `on_lookup_complete` decrements `in_flight` and
    //    removes at zero, leaving zero leaks and bounding the map by in-flight count.
    let attr_nolive = mount.create(ROOT_INODE, "nolive.txt", 0o644, 0, 0).unwrap();
    let (l_nl1, _) = backing
        .lookup_with_thread(&thread, ROOT_INODE, b"nolive.txt")
        .unwrap()
        .unwrap();
    let (l_nl2, _) = backing
        .lookup_with_thread(&thread, ROOT_INODE, b"nolive.txt")
        .unwrap()
        .unwrap();
    assert_ne!(l_nl1.backend_id, l_nl2.backend_id);
    assert_eq!(
        state
            .table
            .read()
            .unwrap()
            .pending_lookups
            .get(&attr_nolive.inode)
            .map(|p| p.in_flight),
        Some(2)
    );
    backing.on_lookup_complete(&thread, l_nl1.ino, l_nl1.file_kind);
    assert_eq!(
        state
            .table
            .read()
            .unwrap()
            .pending_lookups
            .get(&attr_nolive.inode)
            .map(|p| p.in_flight),
        Some(1)
    );
    backing.on_lookup_complete(&thread, l_nl2.ino, l_nl2.file_kind);
    assert_no_bookkeeping_for(
        &state,
        attr_nolive.inode,
        attr_nolive.inode,
        l_nl1.backend_id,
    );
    assert_no_bookkeeping_for(
        &state,
        attr_nolive.inode,
        attr_nolive.inode,
        l_nl2.backend_id,
    );
    let _ = transport;
}

#[test]
fn failed_dentry_insert_after_commit_frees_candidate_and_preserves_pinned_old_inode() {
    let UnitBackingFixture {
        transport,
        mount,
        state,
        backing,
        quiescence,
        fs,
    } = make_unit_backing();
    let thread = quiescence.register();

    // Case 1: Cold lookup where `insert_new_dentry_locked` fails after
    // `register_or_get_inode` committed `h_cand` (no pre-existing `h_old`).
    let attr_cold = mount
        .create(ROOT_INODE, "fail_cold.txt", 0o644, 0, 0)
        .unwrap();
    let (looked_cold, _) = backing
        .lookup_with_thread(&thread, ROOT_INODE, b"fail_cold.txt")
        .unwrap()
        .unwrap();
    let h_cand = alloc_inode_for_entry(&fs, &thread, &looked_cold);
    {
        let pin = thread.pin();
        assert!(
            backing
                .register_or_get_inode(&pin, &fs, looked_cold.ino, h_cand)
                .is_none()
        );
    }
    // Kernel frees `h_cand` via `unpin_inode` (`nlink > 0`), then drops `_lookup_complete`.
    backing.on_inode_free_with_thread(
        &thread,
        looked_cold.ino,
        h_cand,
        VOLUME_FILE_KIND,
        looked_cold.backend_id,
        1,
    );
    backing.on_lookup_complete(&thread, looked_cold.ino, looked_cold.file_kind);
    assert_no_bookkeeping_for(
        &state,
        attr_cold.inode,
        attr_cold.inode,
        looked_cold.backend_id,
    );

    // Case 2: Revalidate-purged `h_old` is still pinned when `h_cand` commits in
    // `register_or_get_inode` and then fails `insert_new_dentry_locked`.
    let h_old = Handle::<Inode>::from_raw_parts(100, 1);
    let entry = create_live_regular(&backing, &thread, b"fail_reval.txt", h_old);
    transport.mutate_attr(entry.ino, |a| {
        a.size = 32;
        a.mtime_unix_ms += 10;
    });
    let (looked_reval, _) = backing
        .lookup_with_thread(&thread, ROOT_INODE, b"fail_reval.txt")
        .unwrap()
        .unwrap();
    assert_eq!(looked_reval.backend_id, entry.backend_id);
    let h_cand2 = alloc_inode_for_entry(&fs, &thread, &looked_reval);
    {
        let pin = thread.pin();
        assert!(
            backing
                .register_or_get_inode(&pin, &fs, looked_reval.ino, h_cand2)
                .is_none()
        );
    }
    // `insert_new_dentry_locked` fails: kernel frees `h_cand2`, then runs `on_lookup_complete`.
    backing.on_inode_free_with_thread(
        &thread,
        looked_reval.ino,
        h_cand2,
        VOLUME_FILE_KIND,
        looked_reval.backend_id,
        1,
    );
    backing.on_lookup_complete(&thread, looked_reval.ino, looked_reval.file_kind);
    {
        let guard = state.table.read().unwrap();
        assert!(!guard.entry_meta.contains_key(&entry.ino));
        assert!(guard.pending_lookups.is_empty());
        assert_eq!(guard.vfs_to_vol.get(&entry.ino), Some(&entry.ino));
        assert_eq!(
            guard.backend_to_vol.get(&entry.backend_id),
            Some(&entry.ino)
        );
        assert_eq!(
            guard.vol_to_backend.get(&entry.ino),
            Some(&entry.backend_id)
        );
        let live = guard.live_vol_inodes.get(&entry.ino).unwrap();
        assert_eq!(live.len(), 1);
        assert!(live.contains_key(&h_old));
    }
    assert_eq!(state.resolve_backend_id(entry.backend_id), Some(entry.ino));
    assert_eq!(state.resolve_vol_ino(entry.ino), Some(entry.ino));

    // When `h_old`'s last pin drops later, all remaining tables clean up completely.
    backing.on_inode_free_with_thread(
        &thread,
        entry.ino,
        h_old,
        VOLUME_FILE_KIND,
        entry.backend_id,
        1,
    );
    assert_no_bookkeeping_for(&state, entry.ino, entry.ino, entry.backend_id);
}

#[test]
fn on_inode_materialized_does_not_steal_ownerless_record_from_moved_dir() {
    let transport = UnitMockTransport::new();
    let blobs = UnitBlobs::new();
    let mnt = make_unit_vfs_mount(transport, blobs, JobId::new(1, 520));
    let thread = mnt.domain.register();

    mnt.vfs
        .mkdir(&thread, mnt.ctx, b"/vol/old_dir", 0o755)
        .unwrap();
    let dir_ino = mnt.vfs.stat(&thread, mnt.ctx, b"/vol/old_dir").unwrap().ino;
    mnt.vfs
        .symlink(&thread, mnt.ctx, b"/target", b"/vol/old_dir/sym")
        .unwrap();

    let state = Arc::clone(&mnt.handle.volume_fs().state);
    let fs = Arc::clone(&mnt.handle.volume_fs().fs);
    let h_old = state
        .table
        .read()
        .unwrap()
        .entry_meta
        .get(&dir_ino)
        .and_then(|m| m.inode)
        .expect("old_dir must have live inode handle");
    // Use a separate registry so dropping `backing` does not unregister `mnt`.
    let backing = VolumeFsBacking {
        state: Arc::clone(&state),
        registry: VolumeFsRegistry::new(),
    };

    // Exact kernel callback order from the review:
    // 1. Rename commits on the volume service and stashes `pending_rename_attrs`.
    backing
        .rename_entry_in_backing(&thread, ROOT_INODE, b"old_dir", ROOT_INODE, b"new_dir", 0)
        .unwrap();
    // 2. Concurrent cold lookup of `"new_dir"` stages, commits for `h_new`, and completes
    //    lookup bookkeeping, then pauses before `on_inode_materialized(dir_ino, h_new)`.
    let (looked, _) = backing
        .lookup_with_thread(&thread, ROOT_INODE, b"new_dir")
        .unwrap()
        .unwrap();
    assert_eq!(looked.ino, dir_ino);
    let h_new = alloc_inode_for_entry(&fs, &thread, &looked);
    assert_ne!(h_new, h_old);
    {
        let pin = thread.pin();
        assert!(
            backing
                .register_or_get_inode(&pin, &fs, looked.ino, h_new)
                .is_none()
        );
    }
    backing.on_lookup_complete(&thread, looked.ino, looked.file_kind);
    // 3. Rename runs locally, replacing `h_new` (`replaced_ino == Some(dir_ino)`); because
    //    two inodes (`h_old`, `h_new`) are registered, `entry_meta[dir_ino]` has no owner.
    backing.on_entry_renamed(
        ROOT_INODE,
        b"old_dir",
        ROOT_INODE,
        b"new_dir",
        dir_ino,
        Some(dir_ino),
        true,
    );
    assert_eq!(
        state
            .table
            .read()
            .unwrap()
            .entry_meta
            .get(&dir_ino)
            .and_then(|m| m.inode),
        None,
        "on_entry_renamed with two live inodes must leave entry_meta without an owner"
    );
    // 4. Stalled lookup resumes `on_inode_materialized(dir_ino, h_new)`, then `h_new`
    //    frees with `nlink == 0` when its replaced dentry drops its last pin.
    backing.on_inode_materialized(dir_ino, h_new);
    backing.on_inode_free_with_thread(
        &thread,
        dir_ino,
        h_new,
        looked.file_kind,
        looked.backend_id,
        0,
    );

    // 5. Moved inode `h_old` still has `vfs_to_vol` and `vol_to_vfs`, and its record is
    //    owned by `h_old` or has no owner, never `h_new`.
    {
        let guard = state.table.read().unwrap();
        assert_eq!(
            guard.vfs_to_vol.get(&dir_ino),
            Some(&dir_ino),
            "h_new free must not remove vfs_to_vol for live moved dir h_old"
        );
        assert!(
            guard
                .vol_to_vfs
                .get(&dir_ino)
                .is_some_and(|inos| inos.contains(&dir_ino)),
            "h_new free must not remove vol_to_vfs for live moved dir h_old"
        );
        let meta = guard
            .entry_meta
            .get(&dir_ino)
            .expect("entry_meta for live moved dir h_old must survive h_new free");
        assert_eq!(meta.name, "new_dir");
        assert_ne!(
            meta.inode,
            Some(h_new),
            "entry_meta must never be owned by dead replaced inode h_new"
        );
        assert!(
            meta.inode.is_none() || meta.inode == Some(h_old),
            "entry_meta must be owned by h_old or ownerless, got {:?}",
            meta.inode
        );
        let live = guard
            .live_vol_inodes
            .get(&dir_ino)
            .expect("live_vol_inodes must still track h_old");
        assert_eq!(live.len(), 1);
        assert!(live.contains_key(&h_old));
    }

    // 6. Symlink under the moved directory survives the next lookup (`revalidate`
    //    must succeed so `d_old` is not purged with its cached symlink child).
    assert!(
        backing.revalidate(&thread, dir_ino) != Revalidated::Stale,
        "moved directory must still revalidate true after h_new free"
    );
    let sym_st = mnt
        .vfs
        .lstat(&thread, mnt.ctx, b"/vol/old_dir/sym")
        .expect("symlink under moved directory must survive the next lookup");
    assert!(is_symlink(sym_st.mode));
    let target = mnt
        .vfs
        .readlink(&thread, mnt.ctx, b"/vol/old_dir/sym")
        .expect("readlink on surviving symlink must succeed");
    assert_eq!(target.as_slice(), b"/target");
}

#[test]
fn lookup_commit_maps_candidate_backend_id_across_concurrent_create_and_second_lookup() {
    for free_created_first in [true, false] {
        let UnitBackingFixture {
            transport: _,
            mount,
            state,
            backing,
            quiescence,
            fs,
        } = make_unit_backing();
        let thread = quiescence.register();

        // Thread C creates `"f"` on the volume service (`vol_ino`) and pauses before
        // recording its `backend_id`; a second mount renames `"f"` -> `"g"`.
        let attr = mount.create(ROOT_INODE, "f", 0o644, 0, 0).unwrap();
        let vol_ino = attr.inode;
        mount.rename(ROOT_INODE, "f", ROOT_INODE, "g").unwrap();

        // Lookup 1 of `"g"` sees no `vol_to_backend[vol_ino]`, allocates fresh `bid1`,
        // stages `pending_lookups[vol_ino]`, and pauses before `parent_guard`.
        let (looked1, _) = backing
            .lookup_with_thread(&thread, ROOT_INODE, b"g")
            .unwrap()
            .unwrap();
        assert_eq!(looked1.ino, vol_ino);
        let bid1 = looked1.backend_id;
        assert_ne!(bid1, 0);

        // Thread C resumes `create_entry_in_backing` + `on_entry_created`, recording
        // `bid_c` for `vol_ino` and attaching live created inode `h_c`.
        let (spec_c, _) = backing
            .prepare_regular_file(&thread, 0o644)
            .unwrap()
            .unwrap();
        let bid_c = spec_c.backend_id;
        assert_ne!(bid_c, bid1);
        let mut spec_c_with_ino = spec_c.clone();
        spec_c_with_ino.explicit_ino = Some(vol_ino);
        let h_c = fs.alloc_inode(&thread, &spec_c_with_ino).unwrap();
        {
            let mut guard = state.table.write().unwrap();
            guard.link_vfs_to_vol(vol_ino, vol_ino);
            guard.backend_to_vol.insert(bid_c, vol_ino);
            guard.vol_to_backend.insert(vol_ino, bid_c);
            guard.entry_meta.insert(
                vol_ino,
                CachedEntryMeta {
                    inode: None,
                    vol_ino,
                    parent_vol_ino: ROOT_INODE,
                    name: "f".to_owned(),
                    attr: attr.clone(),
                },
            );
        }
        backing.on_entry_created(ROOT_INODE, b"f", vol_ino, h_c, spec_c.mode, bid_c);

        // Lookup 2 of `"g"` sees `vol_to_backend[vol_ino] == bid_c`.
        let (looked2, _) = backing
            .lookup_with_thread(&thread, ROOT_INODE, b"g")
            .unwrap()
            .unwrap();
        assert_eq!(looked2.ino, vol_ino);
        assert_eq!(looked2.backend_id, bid_c);

        // Lookup 1 acquires `parent_guard` first, allocates `h_1` carrying `bid1`, commits
        // via `register_or_get_inode`, and completes lookup.
        let h_1 = alloc_inode_for_entry(&fs, &thread, &looked1);
        {
            let pin = thread.pin();
            assert!(
                backing
                    .register_or_get_inode(&pin, &fs, looked1.ino, h_1)
                    .is_none()
            );
        }
        backing.on_lookup_complete(&thread, looked1.ino, looked1.file_kind);
        // Lookup 2 sees the cached entry, discards `looked2`, and completes lookup.
        backing.on_lookup_complete(&thread, looked2.ino, looked2.file_kind);

        assert!(state.table.read().unwrap().pending_lookups.is_empty());
        {
            let guard = state.table.read().unwrap();
            assert_eq!(guard.backend_to_vol.get(&bid1), Some(&vol_ino));
            assert_eq!(guard.backend_to_vol.get(&bid_c), Some(&vol_ino));
            assert_eq!(guard.vol_to_backend.get(&vol_ino), Some(&bid1));
        }

        // Both `h_1` (`bid1`) and `h_c` (`bid_c`) must resolve and open cleanly.
        assert_eq!(
            state.resolve_backend_id(bid1),
            Some(vol_ino),
            "free_created_first={free_created_first}: accepted inode bid1 must resolve"
        );
        let (tok1, aux1) = backing
            .registry
            .on_open(&thread, bid1, FsOpenFlags::RDONLY)
            .expect("open of accepted inode h_1 must succeed");
        backing.registry.abort_open(&thread, tok1, aux1);

        assert_eq!(
            state.resolve_backend_id(bid_c),
            Some(vol_ino),
            "free_created_first={free_created_first}: created inode bid_c must resolve"
        );
        let (tok_c, aux_c) = backing
            .registry
            .on_open(&thread, bid_c, FsOpenFlags::RDONLY)
            .expect("open of created inode h_c must succeed");
        backing.registry.abort_open(&thread, tok_c, aux_c);

        // Free the two live inodes in either order; the survivor must keep resolving
        // until freed, and after both free no backend map entry may remain.
        let (first_h, first_bid, second_h, second_bid) = if free_created_first {
            (h_c, bid_c, h_1, bid1)
        } else {
            (h_1, bid1, h_c, bid_c)
        };

        backing.on_inode_free_with_thread(
            &thread,
            vol_ino,
            first_h,
            VOLUME_FILE_KIND,
            first_bid,
            1,
        );
        {
            let guard = state.table.read().unwrap();
            assert!(
                !guard.backend_to_vol.contains_key(&first_bid),
                "free_created_first={free_created_first}: freed inode's backend_id must be removed"
            );
            assert_eq!(guard.backend_to_vol.get(&second_bid), Some(&vol_ino));
            assert_eq!(guard.vol_to_backend.get(&vol_ino), Some(&second_bid));
        }
        assert_eq!(
            state.resolve_backend_id(second_bid),
            Some(vol_ino),
            "free_created_first={free_created_first}: surviving inode must still resolve after first free"
        );
        let (tok_s, aux_s) = backing
            .registry
            .on_open(&thread, second_bid, FsOpenFlags::RDONLY)
            .expect("open of surviving inode must succeed after first free");
        backing.registry.abort_open(&thread, tok_s, aux_s);

        backing.on_inode_free_with_thread(
            &thread,
            vol_ino,
            second_h,
            VOLUME_FILE_KIND,
            second_bid,
            1,
        );
        {
            let guard = state.table.read().unwrap();
            assert!(
                guard.backend_to_vol.is_empty(),
                "free_created_first={free_created_first}: backend_to_vol leaked after all inodes freed: {:?}",
                guard.backend_to_vol
            );
            assert!(
                guard.vol_to_backend.is_empty(),
                "free_created_first={free_created_first}: vol_to_backend leaked after all inodes freed: {:?}",
                guard.vol_to_backend
            );
        }
        assert_no_bookkeeping_for(&state, vol_ino, vol_ino, bid1);
        assert_no_bookkeeping_for(&state, vol_ino, vol_ino, bid_c);
    }
}

#[test]
fn two_cold_lookups_with_different_fresh_backend_ids_only_accepted_id_is_recorded() {
    let UnitBackingFixture {
        transport: _,
        mount,
        state,
        backing,
        quiescence,
        fs,
    } = make_unit_backing();
    let thread = quiescence.register();

    let attr = mount.create(ROOT_INODE, "cold.txt", 0o644, 0, 0).unwrap();
    let vol_ino = attr.inode;

    // Two cold lookups in flight before any commit: each gets a distinct fresh id
    // recorded nowhere until a commit.
    let (looked1, _) = backing
        .lookup_with_thread(&thread, ROOT_INODE, b"cold.txt")
        .unwrap()
        .unwrap();
    let (looked2, _) = backing
        .lookup_with_thread(&thread, ROOT_INODE, b"cold.txt")
        .unwrap()
        .unwrap();
    assert_eq!(looked1.ino, vol_ino);
    assert_eq!(looked2.ino, vol_ino);
    let bid1 = looked1.backend_id;
    let bid2 = looked2.backend_id;
    assert_ne!(bid1, 0);
    assert_ne!(bid2, 0);
    assert_ne!(
        bid1, bid2,
        "two uncached cold lookups must allocate distinct fresh backend ids"
    );
    {
        let guard = state.table.read().unwrap();
        assert!(guard.backend_to_vol.is_empty());
        assert!(guard.vol_to_backend.is_empty());
    }

    // Second lookup is accepted; first lookup is discarded.
    let h_2 = alloc_inode_for_entry(&fs, &thread, &looked2);
    {
        let pin = thread.pin();
        assert!(
            backing
                .register_or_get_inode(&pin, &fs, looked2.ino, h_2)
                .is_none()
        );
    }
    backing.on_lookup_complete(&thread, looked2.ino, looked2.file_kind);
    backing.on_lookup_complete(&thread, looked1.ino, looked1.file_kind);

    {
        let guard = state.table.read().unwrap();
        assert!(guard.pending_lookups.is_empty());
        assert!(
            !guard.backend_to_vol.contains_key(&bid1),
            "discarded first lookup's fresh id must be recorded nowhere"
        );
        assert_eq!(guard.backend_to_vol.get(&bid2), Some(&vol_ino));
        assert_eq!(guard.vol_to_backend.get(&vol_ino), Some(&bid2));
    }
    assert_eq!(state.resolve_backend_id(bid1), None);
    assert_eq!(state.resolve_backend_id(bid2), Some(vol_ino));
    let (tok, aux) = backing
        .registry
        .on_open(&thread, bid2, FsOpenFlags::RDONLY)
        .expect("open of accepted second lookup inode must succeed");
    backing.registry.abort_open(&thread, tok, aux);

    backing.on_inode_free_with_thread(&thread, vol_ino, h_2, VOLUME_FILE_KIND, bid2, 1);
    assert_no_bookkeeping_for(&state, vol_ino, vol_ino, bid1);
    assert_no_bookkeeping_for(&state, vol_ino, vol_ino, bid2);
}
