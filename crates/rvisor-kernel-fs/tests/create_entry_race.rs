#![forbid(unsafe_code)]

//! Deterministic interleaving tests for `Filesystem::create_entry` (and sibling
//! `remove_entry`) unlocked backing-mutation windows (issue #1653).

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::{Dentry, FsContext, Inode};
use rvisor_kernel_core::{Host, HostError, HostRegion, RegionId, init_host};
use rvisor_kernel_fs::{
    BackingEntry, BackingMetaExtra, CreateInodeSpec, FdTable, FileKind, FileOpContext, FileOps,
    Filesystem, FilesystemConfig, FsBacking, MountFlags, OpenFlags, RENAME_NOREPLACE, S_IFDIR,
    S_IFMT, S_IFREG, Stat, TmpFs, TmpFsConfig, Vfs,
};
use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread, held_lock_count};
use rvisor_kernel_task::TaskTables;

#[repr(C, align(4096))]
#[derive(Clone)]
struct AlignedPage([u8; 4096]);

struct RaceTestHost {
    next_id: AtomicU64,
    regions: Mutex<HashMap<RegionId, Box<[AlignedPage]>>>,
    start: Instant,
}

impl Host for RaceTestHost {
    fn page_size(&self) -> usize {
        4096
    }

    fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
        if len == 0 {
            return Err(HostError::InvalidArgument);
        }
        let pages = len.div_ceil(4096);
        let backing = vec![AlignedPage([0u8; 4096]); pages].into_boxed_slice();
        let base = backing.as_ptr() as usize;
        let id = RegionId(self.next_id.fetch_add(1, Ordering::Relaxed));
        self.regions.lock().unwrap().insert(id, backing);
        Ok(HostRegion {
            id,
            base,
            len: pages * 4096,
        })
    }

    fn alloc_backing(&self, len: usize) -> Result<HostRegion, HostError> {
        self.alloc_region(len)
    }

    fn map_readonly_private(&self, _: u64, _: u64, _: usize) -> Result<HostRegion, HostError> {
        Err(HostError::Unsupported)
    }

    fn release_region(&self, region: RegionId) -> Result<(), HostError> {
        self.regions
            .lock()
            .unwrap()
            .remove(&region)
            .ok_or(HostError::NotFound)?;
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
        _: &mut [u64],
    ) -> Result<usize, HostError> {
        Err(HostError::Unsupported)
    }

    fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError> {
        for (i, b) in buf.iter_mut().enumerate() {
            *b = ((i.wrapping_mul(31) ^ 0xA5) as u8) | 1;
        }
        Ok(())
    }

    fn monotonic_nanos(&self) -> u64 {
        self.start.elapsed().as_nanos() as u64
    }

    fn boottime_nanos(&self) -> u64 {
        self.monotonic_nanos()
    }

    fn realtime_nanos(&self) -> u64 {
        1_760_000_000_000_000_000u64.saturating_add(self.monotonic_nanos())
    }

    fn write_console(&self, _: &[u8]) {}
}

fn ensure_host() {
    static HOST: OnceLock<RaceTestHost> = OnceLock::new();
    let _ = init_host(HOST.get_or_init(|| RaceTestHost {
        next_id: AtomicU64::new(1),
        regions: Mutex::new(HashMap::new()),
        start: Instant::now(),
    }));
}

const TEST_VOL_KIND: FileKind = FileKind::from_raw(FileKind::CUSTOM_BASE + 29);

struct SimpleVolFileOps;

impl FileOps for SimpleVolFileOps {
    fn read(&self, _: &FileOpContext<'_>, _: &mut [u8]) -> Result<usize, Errno> {
        Ok(0)
    }
    fn write(&self, _: &FileOpContext<'_>, data: &[u8]) -> Result<usize, Errno> {
        Ok(data.len())
    }
    fn stat(&self, ctx: &FileOpContext<'_>) -> Result<Stat, Errno> {
        ctx.fs.ok_or(Errno::EBADF)?.stat_inode(ctx.inode)
    }
}

type VoidHook = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct BackingState {
    entries: HashMap<(u64, Vec<u8>), BackingEntry>,
    entry_meta: HashMap<u64, Option<Handle<Inode>>>,
    known_inos: HashMap<u64, u64>,
    created_calls: Vec<(u64, Vec<u8>, u64)>,
    materialized_calls: Vec<(u64, Handle<Inode>)>,
    recorded_errors: Vec<String>,
    fail_next_create: Option<Errno>,
}

struct RaceBacking {
    next_ino: AtomicU64,
    revalidate_enabled: bool,
    state: Mutex<BackingState>,
    after_create_hook: Mutex<Option<VoidHook>>,
    on_create_eexist_hook: Mutex<Option<VoidHook>>,
    after_remove_hook: Mutex<Option<VoidHook>>,
    before_lookup_hook: Mutex<Option<VoidHook>>,
}

impl RaceBacking {
    fn new(revalidate_enabled: bool) -> Arc<Self> {
        Arc::new(Self {
            next_ino: AtomicU64::new(5000),
            revalidate_enabled,
            state: Mutex::new(BackingState::default()),
            after_create_hook: Mutex::new(None),
            on_create_eexist_hook: Mutex::new(None),
            after_remove_hook: Mutex::new(None),
            before_lookup_hook: Mutex::new(None),
        })
    }

    fn set_hook(slot: &Mutex<Option<VoidHook>>, hook: impl FnOnce() + Send + 'static) {
        *slot.lock().unwrap() = Some(Box::new(hook));
    }

    fn fire_hook(slot: &Mutex<Option<VoidHook>>) {
        let hook = slot.lock().unwrap().take();
        if let Some(f) = hook {
            f();
        }
    }

    fn seed_regular(&self, parent_ino: u64, name: &[u8]) -> u64 {
        let ino = self.next_ino.fetch_add(1, Ordering::Relaxed);
        let entry = BackingEntry {
            ino,
            mode: S_IFREG | 0o644,
            uid: 1000,
            gid: 1000,
            nlink: 1,
            size: 0,
            rdev: 0,
            file_kind: TEST_VOL_KIND,
            backend_id: ino,
            symlink_target: None,
        };
        let mut st = self.state.lock().unwrap();
        st.entries.insert((parent_ino, name.to_vec()), entry);
        st.known_inos.insert(ino, ino);
        st.entry_meta.insert(ino, None);
        ino
    }

    fn backing_names(&self, parent_ino: u64) -> BTreeMap<Vec<u8>, u64> {
        self.state
            .lock()
            .unwrap()
            .entries
            .iter()
            .filter(|((p, _), _)| *p == parent_ino)
            .map(|((_, name), entry)| (name.clone(), entry.ino))
            .collect()
    }

    fn clear_logs(&self) {
        let mut st = self.state.lock().unwrap();
        st.created_calls.clear();
        st.materialized_calls.clear();
    }
}

impl FsBacking for RaceBacking {
    fn supports_lookup_miss(&self) -> bool {
        true
    }
    fn has_backing_mutations(&self) -> bool {
        true
    }
    fn allows_hard_links(&self) -> bool {
        false
    }
    fn needs_revalidate(&self) -> bool {
        self.revalidate_enabled
    }

    fn revalidate(&self, _: &RegisteredThread, ino: u64) -> bool {
        ino == 1
            || self
                .state
                .lock()
                .unwrap()
                .entries
                .values()
                .any(|e| e.ino == ino)
    }

    fn lookup_with_thread(
        &self,
        _: &RegisteredThread,
        parent_ino: u64,
        name: &[u8],
    ) -> Result<Option<(BackingEntry, BackingMetaExtra)>, Errno> {
        assert_eq!(held_lock_count(), 0);
        Self::fire_hook(&self.before_lookup_hook);
        let mut st = self.state.lock().unwrap();
        let Some(entry) = st.entries.get(&(parent_ino, name.to_vec())).cloned() else {
            return Ok(None);
        };
        st.known_inos.insert(entry.ino, entry.ino);
        st.entry_meta.entry(entry.ino).or_insert(None);
        let extra = BackingMetaExtra {
            evictable: Some(true),
            ..BackingMetaExtra::default()
        };
        Ok(Some((entry, extra)))
    }

    fn on_inode_materialized(&self, ino: u64, inode: Handle<Inode>) {
        let mut st = self.state.lock().unwrap();
        st.materialized_calls.push((ino, inode));
        st.entry_meta.insert(ino, Some(inode));
    }

    fn create_entry_in_backing(
        &self,
        _: &RegisteredThread,
        parent_ino: u64,
        name: &[u8],
        spec: &CreateInodeSpec,
    ) -> Result<Option<BackingEntry>, Errno> {
        assert_eq!(held_lock_count(), 0);
        let entry = {
            let mut st = self.state.lock().unwrap();
            if let Some(err) = st.fail_next_create.take() {
                return Err(err);
            }
            let key = (parent_ino, name.to_vec());
            if st.entries.contains_key(&key) {
                drop(st);
                Self::fire_hook(&self.on_create_eexist_hook);
                return Err(Errno::EEXIST);
            }
            let ino = self.next_ino.fetch_add(1, Ordering::Relaxed);
            let is_reg = (spec.mode & S_IFMT) == S_IFREG;
            let is_dir = (spec.mode & S_IFMT) == S_IFDIR;
            let entry = BackingEntry {
                ino,
                mode: spec.mode,
                uid: 1000,
                gid: 1000,
                nlink: if is_dir { 2 } else { 1 },
                size: spec.size,
                rdev: spec.rdev,
                file_kind: if is_reg {
                    TEST_VOL_KIND
                } else {
                    spec.file_kind
                },
                backend_id: ino,
                symlink_target: spec.symlink_target.clone(),
            };
            st.entries.insert(key, entry.clone());
            st.known_inos.insert(ino, ino);
            st.entry_meta.insert(ino, None);
            entry
        };
        Self::fire_hook(&self.after_create_hook);
        Ok(Some(entry))
    }

    fn remove_entry_in_backing(
        &self,
        _: &RegisteredThread,
        parent_ino: u64,
        name: &[u8],
        _: bool,
    ) -> Result<(), Errno> {
        assert_eq!(held_lock_count(), 0);
        if self
            .state
            .lock()
            .unwrap()
            .entries
            .remove(&(parent_ino, name.to_vec()))
            .is_none()
        {
            return Err(Errno::ENOENT);
        }
        Self::fire_hook(&self.after_remove_hook);
        Ok(())
    }

    fn rename_entry_in_backing(
        &self,
        _: &RegisteredThread,
        old_parent_ino: u64,
        old_name: &[u8],
        new_parent_ino: u64,
        new_name: &[u8],
        flags: u32,
    ) -> Result<(), Errno> {
        assert_eq!(held_lock_count(), 0);
        let mut st = self.state.lock().unwrap();
        let dst_key = (new_parent_ino, new_name.to_vec());
        if let Some(existing) = st.entries.get(&dst_key) {
            if (flags & RENAME_NOREPLACE) != 0 {
                return Err(Errno::EEXIST);
            }
            if st.entry_meta.get(&existing.ino) == Some(&None) {
                let ino = existing.ino;
                st.recorded_errors.push(format!(
                    "rename clobbered un-materialized backing ino {ino}"
                ));
            }
        }
        let entry = st
            .entries
            .remove(&(old_parent_ino, old_name.to_vec()))
            .ok_or(Errno::ENOENT)?;
        st.entries.insert(dst_key, entry);
        Ok(())
    }

    fn on_entry_created(
        &self,
        parent_ino: u64,
        name: &[u8],
        child_ino: u64,
        child_inode: Handle<Inode>,
        _: u32,
        _: u64,
    ) {
        let mut st = self.state.lock().unwrap();
        st.created_calls
            .push((parent_ino, name.to_vec(), child_ino));
        if let Some(slot) = st.entry_meta.get_mut(&child_ino) {
            if slot.is_some() {
                st.recorded_errors
                    .push(format!("on_entry_created on live ino {child_ino}"));
                return;
            }
            *slot = Some(child_inode);
        } else if st.known_inos.contains_key(&child_ino) {
            st.recorded_errors
                .push(format!("on_entry_created on removed ino {child_ino}"));
            return;
        }
        if !st
            .entries
            .get(&(parent_ino, name.to_vec()))
            .is_some_and(|e| e.ino == child_ino)
        {
            st.recorded_errors.push(format!(
                "on_entry_created for ({parent_ino}, {:?}) -> {child_ino} absent in backing",
                String::from_utf8_lossy(name)
            ));
        }
    }

    fn on_entry_removed(&self, _: u64, _: &[u8], child_ino: u64, _: bool) {
        self.state.lock().unwrap().entry_meta.remove(&child_ino);
    }

    fn on_entry_renamed(
        &self,
        _: u64,
        _: &[u8],
        _: u64,
        _: &[u8],
        _: u64,
        replaced_ino: Option<u64>,
        _: bool,
    ) {
        if let Some(r_ino) = replaced_ino {
            self.state.lock().unwrap().entry_meta.remove(&r_ino);
        }
    }

    fn on_inode_free_with_thread(
        &self,
        _: &RegisteredThread,
        ino: u64,
        inode: Handle<Inode>,
        _: FileKind,
        _: u64,
        _: u32,
    ) {
        let mut st = self.state.lock().unwrap();
        if st.entry_meta.get(&ino) == Some(&Some(inode)) {
            st.entry_meta.remove(&ino);
        }
        if !st.entry_meta.contains_key(&ino) {
            st.known_inos.remove(&ino);
        }
    }
}

struct TestEnv {
    vfs: Arc<Vfs>,
    thread: RegisteredThread,
    fs_ctx: Handle<FsContext>,
    fd_table: Arc<FdTable>,
    vol_fs: Arc<Filesystem>,
    backing: Arc<RaceBacking>,
}

impl TestEnv {
    fn new(revalidate_enabled: bool) -> Self {
        ensure_host();
        let q = QuiescenceDomain::new();
        let tasks = Arc::new(TaskTables::new(Arc::clone(&q)).unwrap());
        let vfs = Vfs::with_tasks(tasks).unwrap();
        vfs.register_file_ops(TEST_VOL_KIND, Arc::new(SimpleVolFileOps));
        let thread = q.register();
        let root_tmpfs = TmpFs::new(
            Arc::clone(&q),
            &thread,
            TmpFsConfig::default(),
            Arc::clone(vfs.mem_store()),
        )
        .unwrap();
        vfs.mount_root(&thread, root_tmpfs.filesystem(), MountFlags::EMPTY)
            .unwrap();
        let fs_ctx = vfs.create_root_fs_context(&thread, 0o022).unwrap();
        vfs.mkdir(&thread, fs_ctx, b"/vol", 0o755).unwrap();

        let backing = RaceBacking::new(revalidate_enabled);
        let vol_fs = Filesystem::new(
            Arc::clone(&q),
            &thread,
            FilesystemConfig {
                fs_type: "race-vol",
                default_evictable: true,
                ..FilesystemConfig::default()
            },
            Some(Arc::clone(&backing) as Arc<dyn FsBacking>),
        )
        .unwrap();
        vfs.mount_at(
            &thread,
            fs_ctx,
            b"/vol",
            Arc::clone(&vol_fs),
            MountFlags::EMPTY,
        )
        .unwrap();

        Self {
            vfs,
            thread,
            fs_ctx,
            fd_table: FdTable::new(1024),
            vol_fs,
            backing,
        }
    }

    fn open_excl(&self, path: &[u8]) -> Result<u32, Errno> {
        open_excl_on(&self.vfs, &self.thread, self.fs_ctx, &self.fd_table, path)
    }

    fn stat_ino(&self, path: &[u8]) -> Result<u64, Errno> {
        self.vfs
            .stat(&self.thread, self.fs_ctx, path)
            .map(|s| s.ino)
    }

    fn fstat_ino(&self, fd: u32) -> u64 {
        self.vfs
            .fstat(&self.thread, &self.fd_table, fd)
            .unwrap()
            .ino
    }

    fn close(&self, fd: u32) {
        self.vfs.close(&self.thread, &self.fd_table, fd).unwrap();
    }

    fn on_after_create(
        &self,
        f: impl FnOnce(&Vfs, &RegisteredThread, Handle<FsContext>) + Send + 'static,
    ) {
        let vfs = Arc::clone(&self.vfs);
        let fs_ctx = self.fs_ctx;
        RaceBacking::set_hook(&self.backing.after_create_hook, move || {
            run_on_other_thread(&vfs, |t2| f(&vfs, t2, fs_ctx));
        });
    }

    fn local_names(&self, dir_dentry: Handle<Dentry>) -> BTreeMap<Vec<u8>, u64> {
        self.vol_fs
            .readdir(&self.thread, dir_dentry)
            .unwrap()
            .into_iter()
            .filter(|e| e.name != b"." && e.name != b"..")
            .map(|e| (e.name, e.ino))
            .collect()
    }

    fn assert_root_synced(&self, expected: &[(&[u8], u64)], expected_inodes: usize) {
        let want: BTreeMap<Vec<u8>, u64> =
            expected.iter().map(|(n, ino)| (n.to_vec(), *ino)).collect();
        assert_eq!(self.local_names(self.vol_fs.root_dentry()), want);
        assert_eq!(self.backing.backing_names(1), want);
        assert_eq!(self.vol_fs.memory_stats().inode_live_rows, expected_inodes);
        assert!(
            self.backing
                .state
                .lock()
                .unwrap()
                .recorded_errors
                .is_empty()
        );
        assert_eq!(held_lock_count(), 0);
    }

    fn created_count(&self) -> usize {
        self.backing.state.lock().unwrap().created_calls.len()
    }

    fn materialized_count(&self) -> usize {
        self.backing.state.lock().unwrap().materialized_calls.len()
    }
}

fn open_excl_on(
    vfs: &Vfs,
    t: &RegisteredThread,
    fs_ctx: Handle<FsContext>,
    fds: &FdTable,
    path: &[u8],
) -> Result<u32, Errno> {
    vfs.open(
        t,
        fs_ctx,
        fds,
        path,
        OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
        0o644,
    )
}

fn run_on_other_thread<F: FnOnce(&RegisteredThread) + Send>(vfs: &Arc<Vfs>, f: F) {
    let q = Arc::clone(vfs.quiescence());
    std::thread::scope(|s| {
        s.spawn(move || f(&q.register())).join().unwrap();
    });
}

const WINDOW: Duration = Duration::from_millis(200);

/// Runs `first` and, once its backing create has returned, starts `second` on another
/// thread and holds the create window open for `WINDOW`: `second` must not finish in it.
fn second_waits_out_create_window<R: Send>(
    env: &TestEnv,
    second: impl FnOnce(&Vfs, &RegisteredThread, Handle<FsContext>) -> R + Send,
    first: impl FnOnce(),
) -> R {
    let (created_tx, created_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let vfs = Arc::clone(&env.vfs);
    let q = Arc::clone(env.vfs.quiescence());
    let fs_ctx = env.fs_ctx;
    std::thread::scope(|s| {
        let b = s.spawn(move || {
            let t2 = q.register();
            created_rx.recv_timeout(Duration::from_secs(10)).unwrap();
            let out = second(&vfs, &t2, fs_ctx);
            let _ = done_tx.send(());
            out
        });
        RaceBacking::set_hook(&env.backing.after_create_hook, move || {
            created_tx.send(()).unwrap();
            assert_eq!(
                done_rx.recv_timeout(WINDOW),
                Err(mpsc::RecvTimeoutError::Timeout),
                "the second operation finished inside the create window"
            );
        });
        first();
        b.join().unwrap()
    })
}

fn purge_after_backing_remove(env: &TestEnv, path: &'static [u8]) {
    let vfs = Arc::clone(&env.vfs);
    let fs_ctx = env.fs_ctx;
    RaceBacking::set_hook(&env.backing.after_remove_hook, move || {
        run_on_other_thread(&vfs, |t2| {
            assert_eq!(vfs.stat(t2, fs_ctx, path).unwrap_err(), Errno::ENOENT);
        });
    });
}

#[test]
fn create_entry_race_lookup_during_window() {
    let env = TestEnv::new(false);

    // 1a. O_CREAT|O_EXCL, mkdir, and mknod: stat during window gets ENOENT; creator succeeds.
    env.on_after_create(|vfs, t2, ctx| {
        assert_eq!(vfs.stat(t2, ctx, b"/vol/foo").unwrap_err(), Errno::ENOENT);
    });
    let fd = env.open_excl(b"/vol/foo").unwrap();
    assert_eq!(env.fstat_ino(fd), 5000);
    assert_eq!(env.stat_ino(b"/vol/foo"), Ok(5000));
    assert_eq!(env.created_count(), 1);
    assert_eq!(env.materialized_count(), 0);
    env.assert_root_synced(&[(b"foo", 5000)], 2);
    env.close(fd);

    env.backing.clear_logs();
    env.on_after_create(|vfs, t2, ctx| {
        assert_eq!(vfs.stat(t2, ctx, b"/vol/sub").unwrap_err(), Errno::ENOENT);
    });
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/vol/sub", 0o755)
        .unwrap();
    assert_eq!(env.stat_ino(b"/vol/sub"), Ok(5001));
    assert_eq!(env.created_count(), 1);
    assert_eq!(env.materialized_count(), 0);

    env.backing.clear_logs();
    env.on_after_create(|vfs, t2, ctx| {
        assert_eq!(vfs.stat(t2, ctx, b"/vol/node").unwrap_err(), Errno::ENOENT);
    });
    env.vfs
        .mknod(&env.thread, env.fs_ctx, b"/vol/node", S_IFREG | 0o644, 0)
        .unwrap();
    assert_eq!(env.stat_ino(b"/vol/node"), Ok(5002));
    assert_eq!(env.created_count(), 1);
    assert_eq!(env.materialized_count(), 0);
    env.assert_root_synced(&[(b"foo", 5000), (b"sub", 5001), (b"node", 5002)], 4);

    // 1b. Lookup that missed cache *before* create_entry started (paused inside
    // lookup_with_thread) must still get ENOENT under parent_guard without materializing.
    env.backing.clear_logs();
    let (b_in_lookup_tx, b_in_lookup_rx) = mpsc::channel();
    let (a_created_tx, a_created_rx) = mpsc::channel();
    let (b_done_tx, b_done_rx) = mpsc::channel();
    RaceBacking::set_hook(&env.backing.before_lookup_hook, move || {
        b_in_lookup_tx.send(()).unwrap();
        a_created_rx.recv().unwrap();
    });
    let vfs = Arc::clone(&env.vfs);
    let q = Arc::clone(env.vfs.quiescence());
    let fs_ctx = env.fs_ctx;
    std::thread::scope(|s| {
        let b = s.spawn(move || {
            let err = vfs.stat(&q.register(), fs_ctx, b"/vol/late").unwrap_err();
            b_done_tx.send(()).unwrap();
            err
        });
        b_in_lookup_rx.recv().unwrap();
        RaceBacking::set_hook(&env.backing.after_create_hook, move || {
            a_created_tx.send(()).unwrap();
            b_done_rx.recv().unwrap();
        });
        let fd_late = env.open_excl(b"/vol/late").unwrap();
        assert_eq!(b.join().unwrap(), Errno::ENOENT);
        assert_eq!(env.fstat_ino(fd_late), 5003);
        env.close(fd_late);
    });
    assert_eq!(env.created_count(), 1);
    assert_eq!(env.materialized_count(), 0);
    env.assert_root_synced(
        &[
            (b"foo", 5000),
            (b"sub", 5001),
            (b"node", 5002),
            (b"late", 5003),
        ],
        5,
    );
}

#[test]
fn create_entry_race_rename_during_window() {
    let env = TestEnv::new(false);
    env.on_after_create(|vfs, t2, ctx| {
        assert_eq!(
            vfs.rename(t2, ctx, b"/vol/foo", b"/vol/bar", 0)
                .unwrap_err(),
            Errno::ENOENT
        );
    });
    let fd = env.open_excl(b"/vol/foo").unwrap();
    assert_eq!(env.fstat_ino(fd), 5000);
    assert_eq!(env.stat_ino(b"/vol/foo"), Ok(5000));
    assert_eq!(env.stat_ino(b"/vol/bar"), Err(Errno::ENOENT));
    assert_eq!(env.created_count(), 1);
    env.assert_root_synced(&[(b"foo", 5000)], 2);
    env.close(fd);
}

#[test]
fn create_entry_race_rename_onto_pending_dest() {
    let mut env = TestEnv::new(false);
    let fd_ex = env.open_excl(b"/vol/existing").unwrap();
    env.close(fd_ex);

    second_waits_out_create_window(
        &env,
        |vfs, t2, ctx| vfs.rename(t2, ctx, b"/vol/existing", b"/vol/foo", 0),
        || {
            let fd_foo = env.open_excl(b"/vol/foo").unwrap();
            env.close(fd_foo);
        },
    )
    .unwrap();
    env.vol_fs.reclaim_memory(&mut env.thread);
    env.assert_root_synced(&[(b"foo", 5000)], 2);
}

#[test]
fn create_entry_race_unlink_during_window() {
    let env = TestEnv::new(false);
    env.on_after_create(|vfs, t2, ctx| {
        assert_eq!(vfs.unlink(t2, ctx, b"/vol/foo").unwrap_err(), Errno::ENOENT);
    });
    let fd = env.open_excl(b"/vol/foo").unwrap();
    assert_eq!(env.fstat_ino(fd), 5000);
    assert_eq!(env.stat_ino(b"/vol/foo"), Ok(5000));
    assert_eq!(env.created_count(), 1);
    env.assert_root_synced(&[(b"foo", 5000)], 2);
    env.close(fd);
}

#[test]
fn create_entry_race_second_creator_waits_for_the_first() {
    let env = TestEnv::new(false);
    let reached_backing = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&reached_backing);
    RaceBacking::set_hook(&env.backing.on_create_eexist_hook, move || {
        seen.store(true, Ordering::Relaxed);
    });

    // open(O_CREAT) without O_EXCL opens the winner's file.
    let mut fd = None;
    let opened = second_waits_out_create_window(
        &env,
        |vfs, t2, ctx| {
            let fds = FdTable::new(16);
            let flags = OpenFlags::RDWR | OpenFlags::CREAT;
            vfs.open(t2, ctx, &fds, b"/vol/foo", flags, 0o644)
                .map(|fd| {
                    let ino = vfs.fstat(t2, &fds, fd).unwrap().ino;
                    vfs.close(t2, &fds, fd).unwrap();
                    ino
                })
        },
        || fd = Some(env.open_excl(b"/vol/foo").unwrap()),
    );
    let fd = fd.unwrap();
    let foo = env.fstat_ino(fd);
    assert_eq!(opened, Ok(foo));
    env.close(fd);

    // The loser of two mkdirs gets EEXIST only once the directory is visible.
    let lost = second_waits_out_create_window(
        &env,
        |vfs, t2, ctx| {
            (
                vfs.mkdir(t2, ctx, b"/vol/sub", 0o755),
                vfs.stat(t2, ctx, b"/vol/sub").map(|s| s.ino),
            )
        },
        || {
            env.vfs
                .mkdir(&env.thread, env.fs_ctx, b"/vol/sub", 0o755)
                .unwrap();
        },
    );
    let sub = env.stat_ino(b"/vol/sub").unwrap();
    assert_eq!(lost, (Err(Errno::EEXIST), Ok(sub)));

    let lost = second_waits_out_create_window(
        &env,
        |vfs, t2, ctx| open_excl_on(vfs, t2, ctx, &FdTable::new(16), b"/vol/bar"),
        || {
            let fd = env.open_excl(b"/vol/bar").unwrap();
            env.close(fd);
        },
    );
    assert_eq!(lost, Err(Errno::EEXIST));
    let bar = env.stat_ino(b"/vol/bar").unwrap();

    assert!(
        !reached_backing.load(Ordering::Relaxed),
        "a second create of a pending name reached the backing"
    );
    assert_eq!(env.created_count(), 3);
    env.assert_root_synced(&[(b"foo", foo), (b"sub", sub), (b"bar", bar)], 4);
}

#[test]
fn create_entry_race_failed_backing_create_does_not_hide_name() {
    let env = TestEnv::new(false);
    env.backing.state.lock().unwrap().fail_next_create = Some(Errno::EIO);
    assert_eq!(env.open_excl(b"/vol/ghost"), Err(Errno::EIO));

    let seeded_ino = env.backing.seed_regular(1, b"ghost");
    assert_eq!(env.stat_ino(b"/vol/ghost"), Ok(seeded_ino));
    env.assert_root_synced(&[(b"ghost", seeded_ino)], 2);
}

#[test]
fn create_entry_race_unrelated_name_unaffected() {
    let env = TestEnv::new(false);
    let existing_ino = env.backing.seed_regular(1, b"existing");

    env.on_after_create(move |vfs, t2, ctx| {
        assert_eq!(
            vfs.stat(t2, ctx, b"/vol/existing").unwrap().ino,
            existing_ino
        );
        let fds = FdTable::new(16);
        let other_fd = open_excl_on(vfs, t2, ctx, &fds, b"/vol/other").unwrap();
        vfs.close(t2, &fds, other_fd).unwrap();
    });

    let fd = env.open_excl(b"/vol/foo").unwrap();
    let foo_ino = env.fstat_ino(fd);
    let other_ino = env.stat_ino(b"/vol/other").unwrap();
    assert_eq!(env.created_count(), 2);
    assert_eq!(env.materialized_count(), 1);
    env.assert_root_synced(
        &[
            (b"existing", existing_ino),
            (b"foo", foo_ino),
            (b"other", other_ino),
        ],
        4,
    );
    env.close(fd);
}

#[test]
fn remove_entry_race_concurrent_revalidate_and_recreate() {
    let mut env = TestEnv::new(true);
    let fd = env.open_excl(b"/vol/foo").unwrap();
    assert_eq!(env.fstat_ino(fd), 5000);
    env.close(fd);

    // During unlink's unlocked window, revalidate purges stale dentry 5000 and creates 5001.
    let vfs = Arc::clone(&env.vfs);
    let fs_ctx = env.fs_ctx;
    RaceBacking::set_hook(&env.backing.after_remove_hook, move || {
        run_on_other_thread(&vfs, |t2| {
            assert_eq!(
                vfs.stat(t2, fs_ctx, b"/vol/foo").unwrap_err(),
                Errno::ENOENT
            );
            let fds = FdTable::new(16);
            let fd_new = open_excl_on(&vfs, t2, fs_ctx, &fds, b"/vol/foo").unwrap();
            assert_eq!(vfs.fstat(t2, &fds, fd_new).unwrap().ino, 5001);
            vfs.close(t2, &fds, fd_new).unwrap();
        });
    });
    env.vfs.unlink(&env.thread, fs_ctx, b"/vol/foo").unwrap();
    env.vol_fs.reclaim_memory(&mut env.thread);
    env.assert_root_synced(&[(b"foo", 5001)], 2);

    // Revalidate-only (no recreate): unlink still returns Ok(()) rather than bogus ENOENT.
    let vfs2 = Arc::clone(&env.vfs);
    RaceBacking::set_hook(&env.backing.after_remove_hook, move || {
        run_on_other_thread(&vfs2, |t2| {
            assert_eq!(
                vfs2.stat(t2, fs_ctx, b"/vol/foo").unwrap_err(),
                Errno::ENOENT
            );
        });
    });
    env.vfs.unlink(&env.thread, fs_ctx, b"/vol/foo").unwrap();
    env.vol_fs.reclaim_memory(&mut env.thread);
    env.assert_root_synced(&[], 1);
}

#[test]
fn remove_entry_race_revalidate_purge_still_accounts_the_removal() {
    let mut env = TestEnv::new(true);
    let nlink = |env: &TestEnv, path: &[u8]| {
        env.vfs
            .stat(&env.thread, env.fs_ctx, path)
            .unwrap()
            .nlink
    };

    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/vol/sub", 0o755)
        .unwrap();
    assert_eq!(nlink(&env, b"/vol"), 3);
    purge_after_backing_remove(&env, b"/vol/sub");
    env.vfs
        .rmdir(&env.thread, env.fs_ctx, b"/vol/sub")
        .unwrap();
    assert_eq!(nlink(&env, b"/vol"), 2);

    let fd = env.open_excl(b"/vol/foo").unwrap();
    let foo = env.fstat_ino(fd);
    purge_after_backing_remove(&env, b"/vol/foo");
    env.vfs
        .unlink(&env.thread, env.fs_ctx, b"/vol/foo")
        .unwrap();
    let open_nlink = env
        .vfs
        .fstat(&env.thread, &env.fd_table, fd)
        .unwrap()
        .nlink;
    assert_eq!(open_nlink, 0);
    assert!(
        !env.backing
            .state
            .lock()
            .unwrap()
            .entry_meta
            .contains_key(&foo),
        "on_entry_removed was not called for the unlinked open file"
    );
    env.close(fd);
    env.vol_fs.reclaim_memory(&mut env.thread);
    env.assert_root_synced(&[], 1);
}
