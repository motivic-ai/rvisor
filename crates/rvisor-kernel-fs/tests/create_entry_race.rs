#![forbid(unsafe_code)]

//! Deterministic interleaving tests for `Filesystem::create_entry` (and sibling
//! `remove_entry`) unlocked backing-mutation windows (issue #1653).

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Barrier, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::{Dentry, FsContext, Inode};
use rvisor_kernel_core::{Host, HostError, HostRegion, RegionId, init_host};
use rvisor_kernel_fs::{
    BackingAttrs, BackingEntry, BackingMetaExtra, CreateInodeSpec, FdTable, FileKind,
    FileOpContext, FileOps, Filesystem, FilesystemConfig, FsBacking, MountFlags, OpenFlags,
    RENAME_EXCHANGE, RENAME_NOREPLACE, Revalidated, S_IFDIR, S_IFLNK, S_IFMT, S_IFREG, Stat, TmpFs,
    TmpFsConfig, Vfs,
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
    cached_paths: HashMap<u64, (u64, Vec<u8>)>,
    known_inos: HashMap<u64, u64>,
    local_symlinks: HashSet<u64>,
    local_symlink_names: HashMap<(u64, Vec<u8>), u64>,
    /// Answered once by `revalidate`, whatever `entries` says.
    fresh_attrs: HashMap<u64, BackingAttrs>,
    created_calls: Vec<(u64, Vec<u8>, u64)>,
    materialized_calls: Vec<(u64, Handle<Inode>)>,
    recorded_errors: Vec<String>,
    fail_next_create: Option<Errno>,
    fail_next_rename: Option<Errno>,
    panic_next_rename: bool,
}

struct RaceBacking {
    next_ino: AtomicU64,
    supports_lookup_miss: bool,
    revalidate_enabled: bool,
    state: Mutex<BackingState>,
    after_create_hook: Mutex<Option<VoidHook>>,
    before_create_fail_hook: Mutex<Option<VoidHook>>,
    on_create_eexist_hook: Mutex<Option<VoidHook>>,
    after_remove_hook: Mutex<Option<VoidHook>>,
    before_lookup_hook: Mutex<Option<VoidHook>>,
    after_lookup_hook: Mutex<Option<VoidHook>>,
    before_revalidate_hook: Mutex<Option<VoidHook>>,
    before_rename_hook: Mutex<Option<VoidHook>>,
    after_rename_hook: Mutex<Option<VoidHook>>,
    on_inode_free_hook: Mutex<Option<VoidHook>>,
}

impl RaceBacking {
    fn new_with_lookup_miss(supports_lookup_miss: bool, revalidate_enabled: bool) -> Arc<Self> {
        Arc::new(Self {
            next_ino: AtomicU64::new(5000),
            supports_lookup_miss,
            revalidate_enabled,
            state: Mutex::new(BackingState::default()),
            after_create_hook: Mutex::new(None),
            before_create_fail_hook: Mutex::new(None),
            on_create_eexist_hook: Mutex::new(None),
            after_remove_hook: Mutex::new(None),
            before_lookup_hook: Mutex::new(None),
            after_lookup_hook: Mutex::new(None),
            before_revalidate_hook: Mutex::new(None),
            before_rename_hook: Mutex::new(None),
            after_rename_hook: Mutex::new(None),
            on_inode_free_hook: Mutex::new(None),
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
        self.supports_lookup_miss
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

    fn revalidate(&self, _: &RegisteredThread, ino: u64) -> Revalidated {
        if ino == 1 {
            return Revalidated::Valid;
        }
        let cached = {
            let st = self.state.lock().unwrap();
            if st.local_symlinks.contains(&ino) {
                return Revalidated::Valid;
            }
            st.cached_paths.get(&ino).cloned()
        };
        Self::fire_hook(&self.before_revalidate_hook);
        let mut st = self.state.lock().unwrap();
        if let Some(attrs) = st.fresh_attrs.remove(&ino) {
            return Revalidated::Fresh(attrs);
        }
        cached
            .is_some_and(|key| st.entries.get(&key).is_some_and(|e| e.ino == ino))
            .into()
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
        st.cached_paths
            .entry(entry.ino)
            .or_insert_with(|| (parent_ino, name.to_vec()));
        let extra = BackingMetaExtra {
            evictable: Some(true),
            ..BackingMetaExtra::default()
        };
        drop(st);
        Self::fire_hook(&self.after_lookup_hook);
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
        if (spec.mode & S_IFMT) == S_IFLNK {
            Self::fire_hook(&self.after_create_hook);
            return Ok(None);
        }
        let entry = {
            let mut st = self.state.lock().unwrap();
            if let Some(err) = st.fail_next_create.take() {
                drop(st);
                Self::fire_hook(&self.before_create_fail_hook);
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
        {
            let mut st = self.state.lock().unwrap();
            if st
                .local_symlink_names
                .contains_key(&(parent_ino, name.to_vec()))
            {
                drop(st);
                Self::fire_hook(&self.after_remove_hook);
                return Ok(());
            }
            if st.entries.remove(&(parent_ino, name.to_vec())).is_none() {
                return Err(Errno::ENOENT);
            }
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
        Self::fire_hook(&self.before_rename_hook);
        {
            let mut st = self.state.lock().unwrap();
            if st.panic_next_rename {
                st.panic_next_rename = false;
                drop(st);
                panic!("injected backing rename panic");
            }
            if let Some(err) = st.fail_next_rename.take() {
                return Err(err);
            }
            let src_key = (old_parent_ino, old_name.to_vec());
            let dst_key = (new_parent_ino, new_name.to_vec());
            if (flags & RENAME_EXCHANGE) != 0 {
                let src_entry = st.entries.remove(&src_key).ok_or(Errno::ENOENT)?;
                let dst_entry = st.entries.remove(&dst_key).ok_or(Errno::ENOENT)?;
                st.entries.insert(dst_key, src_entry);
                st.entries.insert(src_key, dst_entry);
            } else {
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
                let entry = st.entries.remove(&src_key).ok_or(Errno::ENOENT)?;
                st.entries.insert(dst_key, entry);
            }
        }
        Self::fire_hook(&self.after_rename_hook);
        Ok(())
    }

    fn on_entry_created(
        &self,
        parent_ino: u64,
        name: &[u8],
        child_ino: u64,
        child_inode: Handle<Inode>,
        mode: u32,
        _: u64,
    ) {
        let mut st = self.state.lock().unwrap();
        if (mode & S_IFMT) == S_IFLNK {
            st.local_symlinks.insert(child_ino);
            st.local_symlink_names
                .insert((parent_ino, name.to_vec()), child_ino);
            return;
        }
        st.created_calls
            .push((parent_ino, name.to_vec(), child_ino));
        if let Some(slot) = st.entry_meta.get_mut(&child_ino) {
            if slot.is_some() {
                st.recorded_errors
                    .push(format!("on_entry_created on live ino {child_ino}"));
                return;
            }
            *slot = Some(child_inode);
            st.cached_paths
                .insert(child_ino, (parent_ino, name.to_vec()));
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

    fn on_entry_removed(&self, parent_ino: u64, name: &[u8], child_ino: u64, _: bool) {
        let mut st = self.state.lock().unwrap();
        st.local_symlink_names.remove(&(parent_ino, name.to_vec()));
        if st.local_symlinks.remove(&child_ino) {
            return;
        }
        st.entry_meta.remove(&child_ino);
        st.cached_paths.remove(&child_ino);
    }

    fn on_entry_renamed(
        &self,
        _: u64,
        _: &[u8],
        new_parent_ino: u64,
        new_name: &[u8],
        moved_ino: u64,
        replaced_ino: Option<u64>,
        _: bool,
    ) {
        let mut st = self.state.lock().unwrap();
        if let Some(r_ino) = replaced_ino {
            if r_ino == moved_ino {
                st.recorded_errors.push(format!(
                    "on_entry_renamed treated moved ino {moved_ino} as replaced"
                ));
            }
            st.entry_meta.remove(&r_ino);
            st.cached_paths.remove(&r_ino);
        }
        if !st.local_symlinks.contains(&moved_ino) {
            st.cached_paths
                .insert(moved_ino, (new_parent_ino, new_name.to_vec()));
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
        Self::fire_hook(&self.on_inode_free_hook);
        let mut st = self.state.lock().unwrap();
        if st.entry_meta.get(&ino) == Some(&Some(inode)) {
            st.entry_meta.remove(&ino);
            st.cached_paths.remove(&ino);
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
        Self::new_with_lookup_miss(true, revalidate_enabled)
    }

    fn new_with_lookup_miss(supports_lookup_miss: bool, revalidate_enabled: bool) -> Self {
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

        let backing = RaceBacking::new_with_lookup_miss(supports_lookup_miss, revalidate_enabled);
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

    fn on_after_rename(
        &self,
        f: impl FnOnce(&Vfs, &RegisteredThread, Handle<FsContext>) + Send + 'static,
    ) {
        let vfs = Arc::clone(&self.vfs);
        let fs_ctx = self.fs_ctx;
        RaceBacking::set_hook(&self.backing.after_rename_hook, move || {
            run_on_other_thread(&vfs, |t2| f(&vfs, t2, fs_ctx));
        });
    }

    fn lookup_dir_dentry(&self, name: &[u8]) -> Handle<Dentry> {
        self.vol_fs
            .lookup_child_pinned(&self.thread, self.vol_fs.root_dentry(), name)
            .unwrap()
    }

    fn assert_dir_synced(
        &self,
        dir_dentry: Handle<Dentry>,
        dir_ino: u64,
        expected: &[(&[u8], u64)],
    ) {
        let want: BTreeMap<Vec<u8>, u64> =
            expected.iter().map(|(n, ino)| (n.to_vec(), *ino)).collect();
        assert_eq!(self.local_names(dir_dentry), want);
        assert_eq!(self.backing.backing_names(dir_ino), want);
        assert!(
            self.backing
                .state
                .lock()
                .unwrap()
                .recorded_errors
                .is_empty(),
            "recorded errors: {:?}",
            self.backing.state.lock().unwrap().recorded_errors
        );
        assert_eq!(held_lock_count(), 0);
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

/// Runs `first` and, once `hook_slot` fires inside its backing window, starts `second`
/// on another thread and holds the window open for `WINDOW`: `second` must not finish in it.
fn second_waits_out_window<R: Send>(
    env: &TestEnv,
    hook_slot: &Mutex<Option<VoidHook>>,
    second: impl FnOnce(&Vfs, &RegisteredThread, Handle<FsContext>) -> R + Send,
    first: impl FnOnce(),
) -> R {
    let (entered_tx, entered_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let vfs = Arc::clone(&env.vfs);
    let q = Arc::clone(env.vfs.quiescence());
    let fs_ctx = env.fs_ctx;
    std::thread::scope(|s| {
        let b = s.spawn(move || {
            let t2 = q.register();
            entered_rx.recv_timeout(Duration::from_secs(10)).unwrap();
            let out = second(&vfs, &t2, fs_ctx);
            let _ = done_tx.send(());
            out
        });
        RaceBacking::set_hook(hook_slot, move || {
            entered_tx.send(()).unwrap();
            assert_eq!(
                done_rx.recv_timeout(WINDOW),
                Err(mpsc::RecvTimeoutError::Timeout),
                "the second operation finished inside the backing window"
            );
        });
        first();
        b.join().unwrap()
    })
}

fn second_waits_out_create_window<R: Send>(
    env: &TestEnv,
    second: impl FnOnce(&Vfs, &RegisteredThread, Handle<FsContext>) -> R + Send,
    first: impl FnOnce(),
) -> R {
    second_waits_out_window(env, &env.backing.after_create_hook, second, first)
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
fn create_entry_race_second_creator_proceeds_after_first_fails() {
    let env = TestEnv::new(false);
    env.backing.state.lock().unwrap().fail_next_create = Some(Errno::EIO);

    let mut first_res = None;
    let second_ino = second_waits_out_window(
        &env,
        &env.backing.before_create_fail_hook,
        |vfs, t2, ctx| {
            let fds = FdTable::new(16);
            let fd = open_excl_on(vfs, t2, ctx, &fds, b"/vol/retry").unwrap();
            let ino = vfs.fstat(t2, &fds, fd).unwrap().ino;
            vfs.close(t2, &fds, fd).unwrap();
            ino
        },
        || first_res = Some(env.open_excl(b"/vol/retry")),
    );
    assert_eq!(first_res, Some(Err(Errno::EIO)));
    assert_eq!(env.stat_ino(b"/vol/retry"), Ok(second_ino));
    assert_eq!(env.created_count(), 1);
    env.assert_root_synced(&[(b"retry", second_ino)], 2);
}

#[test]
fn remove_entry_race_concurrent_revalidate_and_recreate() {
    let mut env = TestEnv::new(true);
    let fd = env.open_excl(b"/vol/foo").unwrap();
    assert_eq!(env.fstat_ino(fd), 5000);
    env.close(fd);

    // During unlink's backing window, a concurrent create waits for unlink to finish
    // locally before creating 5001.
    let created_ino = second_waits_out_window(
        &env,
        &env.backing.after_remove_hook,
        |vfs, t2, ctx| {
            let fds = FdTable::new(16);
            let fd_new = open_excl_on(vfs, t2, ctx, &fds, b"/vol/foo").unwrap();
            let ino = vfs.fstat(t2, &fds, fd_new).unwrap().ino;
            vfs.close(t2, &fds, fd_new).unwrap();
            ino
        },
        || {
            env.vfs
                .unlink(&env.thread, env.fs_ctx, b"/vol/foo")
                .unwrap();
        },
    );
    assert_eq!(created_ino, 5001);
    env.vol_fs.reclaim_memory(&mut env.thread);
    env.assert_root_synced(&[(b"foo", 5001)], 2);

    // Concurrent stat during unlink sees the pre-remove dentry without purging it.
    let vfs2 = Arc::clone(&env.vfs);
    let fs_ctx = env.fs_ctx;
    RaceBacking::set_hook(&env.backing.after_remove_hook, move || {
        run_on_other_thread(&vfs2, |t2| {
            assert_eq!(vfs2.stat(t2, fs_ctx, b"/vol/foo").unwrap().ino, 5001);
        });
    });
    env.vfs.unlink(&env.thread, fs_ctx, b"/vol/foo").unwrap();
    env.vol_fs.reclaim_memory(&mut env.thread);
    env.assert_root_synced(&[], 1);
}

#[test]
fn remove_entry_race_revalidate_purge_still_accounts_the_removal() {
    let mut env = TestEnv::new(true);
    let nlink =
        |env: &TestEnv, path: &[u8]| env.vfs.stat(&env.thread, env.fs_ctx, path).unwrap().nlink;

    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/vol/sub", 0o755)
        .unwrap();
    let sub_ino = env.stat_ino(b"/vol/sub").unwrap();
    assert_eq!(nlink(&env, b"/vol"), 3);
    let vfs = Arc::clone(&env.vfs);
    let fs_ctx = env.fs_ctx;
    RaceBacking::set_hook(&env.backing.after_remove_hook, move || {
        run_on_other_thread(&vfs, |t2| {
            assert_eq!(vfs.stat(t2, fs_ctx, b"/vol/sub").unwrap().ino, sub_ino);
        });
    });
    env.vfs.rmdir(&env.thread, env.fs_ctx, b"/vol/sub").unwrap();
    assert_eq!(nlink(&env, b"/vol"), 2);

    let fd = env.open_excl(b"/vol/foo").unwrap();
    let foo = env.fstat_ino(fd);
    let vfs2 = Arc::clone(&env.vfs);
    RaceBacking::set_hook(&env.backing.after_remove_hook, move || {
        run_on_other_thread(&vfs2, |t2| {
            assert_eq!(vfs2.stat(t2, fs_ctx, b"/vol/foo").unwrap().ino, foo);
        });
    });
    env.vfs
        .unlink(&env.thread, env.fs_ctx, b"/vol/foo")
        .unwrap();
    let open_nlink = env.vfs.fstat(&env.thread, &env.fd_table, fd).unwrap().nlink;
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

fn fresh_attrs() -> BackingAttrs {
    BackingAttrs {
        mode: 0o2750,
        uid: 7,
        gid: 8,
        nlink: 9,
        size: 12_288,
        atime_ns: None,
        mtime_ns: Some(2_000_000_000),
        ctime_ns: Some(3_000_000_000),
    }
}

#[test]
fn fresh_revalidation_updates_stat_and_keeps_the_directory_its_child_and_a_local_symlink() {
    let env = TestEnv::new(true);
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/vol/sub", 0o755)
        .unwrap();
    let fd = env.open_excl(b"/vol/sub/f").unwrap();
    env.close(fd);
    let child = env.stat_ino(b"/vol/sub/f").unwrap();
    env.vfs
        .symlink(&env.thread, env.fs_ctx, b"target", b"/vol/sub/sym")
        .unwrap();
    let stat = |path: &[u8]| env.vfs.stat(&env.thread, env.fs_ctx, path).unwrap();
    let before = stat(b"/vol/sub");
    let materialized = env.backing.state.lock().unwrap().materialized_calls.len();

    env.backing
        .state
        .lock()
        .unwrap()
        .fresh_attrs
        .insert(before.ino, fresh_attrs());
    let after = stat(b"/vol/sub");
    assert!(env.backing.state.lock().unwrap().fresh_attrs.is_empty());
    assert_eq!(
        Stat {
            mode: S_IFDIR | 0o2750,
            uid: 7,
            gid: 8,
            nlink: 9,
            size: 12_288,
            mtime_ns: 2_000_000_000,
            ctime_ns: 3_000_000_000,
            blocks: after.blocks,
            ..before
        },
        after
    );

    assert_eq!(stat(b"/vol/sub"), after);
    assert_eq!(env.stat_ino(b"/vol/sub/f"), Ok(child));
    assert_eq!(
        env.vfs
            .readlink(&env.thread, env.fs_ctx, b"/vol/sub/sym")
            .unwrap(),
        b"target"
    );
    assert_eq!(
        env.backing.state.lock().unwrap().materialized_calls.len(),
        materialized
    );
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn fresh_revalidation_leaves_the_size_of_a_regular_file() {
    let env = TestEnv::new(true);
    let fd = env.open_excl(b"/vol/f").unwrap();
    env.close(fd);
    let before = env.vfs.stat(&env.thread, env.fs_ctx, b"/vol/f").unwrap();
    env.backing
        .state
        .lock()
        .unwrap()
        .fresh_attrs
        .insert(before.ino, fresh_attrs());
    let after = env.vfs.stat(&env.thread, env.fs_ctx, b"/vol/f").unwrap();
    assert_eq!(after.size, before.size);
    assert_eq!(after.mode, (before.mode & S_IFMT) | 0o2750);
    assert_eq!((after.ino, after.nlink), (before.ino, 9));
}

#[test]
fn fresh_revalidation_with_a_link_count_of_zero_is_stale() {
    let env = TestEnv::new(true);
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/vol/sub", 0o755)
        .unwrap();
    let before = env.vfs.stat(&env.thread, env.fs_ctx, b"/vol/sub").unwrap();
    env.backing.state.lock().unwrap().fresh_attrs.insert(
        before.ino,
        BackingAttrs {
            nlink: 0,
            ..fresh_attrs()
        },
    );

    let after = env.vfs.stat(&env.thread, env.fs_ctx, b"/vol/sub").unwrap();
    assert!(env.backing.state.lock().unwrap().fresh_attrs.is_empty());
    assert_eq!((after.nlink, after.mode), (before.nlink, before.mode));
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn fresh_revalidation_of_a_directory_removed_meanwhile_does_no_harm() {
    let env = TestEnv::new(true);
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/vol/sub", 0o755)
        .unwrap();
    let ino = env.stat_ino(b"/vol/sub").unwrap();
    env.backing
        .state
        .lock()
        .unwrap()
        .fresh_attrs
        .insert(ino, fresh_attrs());

    let vfs = Arc::clone(&env.vfs);
    let fs_ctx = env.fs_ctx;
    RaceBacking::set_hook(&env.backing.before_revalidate_hook, move || {
        run_on_other_thread(&vfs, |t2| {
            vfs.rmdir(t2, fs_ctx, b"/vol/sub").unwrap();
        });
    });

    // The answer arrives for a directory that is no longer there.
    assert_eq!(env.stat_ino(b"/vol/sub"), Err(Errno::ENOENT));
    assert!(env.backing.before_revalidate_hook.lock().unwrap().is_none());
    assert!(env.backing.state.lock().unwrap().fresh_attrs.is_empty());
    assert_eq!(env.stat_ino(b"/vol/sub"), Err(Errno::ENOENT));
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn remove_entry_race_local_symlink_double_unlink() {
    let mut env = TestEnv::new(true);
    env.vfs
        .symlink(&env.thread, env.fs_ctx, b"target", b"/vol/sym")
        .unwrap();

    let mut first_res = None;
    let second_res = second_waits_out_window(
        &env,
        &env.backing.after_remove_hook,
        |vfs, t2, ctx| vfs.unlink(t2, ctx, b"/vol/sym"),
        || first_res = Some(env.vfs.unlink(&env.thread, env.fs_ctx, b"/vol/sym")),
    );
    assert_eq!(first_res, Some(Ok(())));
    assert_eq!(second_res, Err(Errno::ENOENT));
    env.vol_fs.reclaim_memory(&mut env.thread);
    env.assert_root_synced(&[], 1);
}

#[test]
fn rename_race_case1_lookup_new_name_during_window() {
    let mut env = TestEnv::new(true);
    let fd_a = env.open_excl(b"/vol/a").unwrap();
    let a_ino = env.fstat_ino(fd_a);
    env.close(fd_a);

    // 1a. Absent destination under RENAME_NOREPLACE: lookup of new name gets ENOENT
    // without materializing a duplicate dentry, so rename succeeds (not bogus EEXIST).
    env.backing.clear_logs();
    env.on_after_rename(|vfs, t2, ctx| {
        assert_eq!(vfs.stat(t2, ctx, b"/vol/b").unwrap_err(), Errno::ENOENT);
    });
    env.vfs
        .rename(
            &env.thread,
            env.fs_ctx,
            b"/vol/a",
            b"/vol/b",
            RENAME_NOREPLACE,
        )
        .unwrap();
    assert_eq!(env.stat_ino(b"/vol/a"), Err(Errno::ENOENT));
    assert_eq!(env.stat_ino(b"/vol/b"), Ok(a_ino));
    assert_eq!(env.materialized_count(), 0);
    env.assert_root_synced(&[(b"b", a_ino)], 2);

    // 1b. Cold lookup that missed cache *before* rename started (paused inside
    // lookup_with_thread) must still get ENOENT under parent_guard without materializing.
    env.backing.clear_logs();
    let (b_in_lookup_tx, b_in_lookup_rx) = mpsc::channel();
    let (a_renamed_tx, a_renamed_rx) = mpsc::channel();
    let (b_done_tx, b_done_rx) = mpsc::channel();
    RaceBacking::set_hook(&env.backing.before_lookup_hook, move || {
        b_in_lookup_tx.send(()).unwrap();
        a_renamed_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    });
    let vfs = Arc::clone(&env.vfs);
    let q = Arc::clone(env.vfs.quiescence());
    let fs_ctx = env.fs_ctx;
    std::thread::scope(|s| {
        let b = s.spawn(move || {
            let err = vfs.stat(&q.register(), fs_ctx, b"/vol/c").unwrap_err();
            b_done_tx.send(()).unwrap();
            err
        });
        b_in_lookup_rx
            .recv_timeout(Duration::from_secs(10))
            .unwrap();
        RaceBacking::set_hook(&env.backing.after_rename_hook, move || {
            a_renamed_tx.send(()).unwrap();
            b_done_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        });
        env.vfs
            .rename(&env.thread, env.fs_ctx, b"/vol/b", b"/vol/c", 0)
            .unwrap();
        assert_eq!(b.join().unwrap(), Errno::ENOENT);
    });
    assert_eq!(env.stat_ino(b"/vol/c"), Ok(a_ino));
    assert_eq!(env.materialized_count(), 0);
    env.assert_root_synced(&[(b"c", a_ino)], 2);

    // 1c. Existing destination: concurrent lookup of new name sees the old target (never
    // ENOENT and never a second materialized dentry) until rename commits locally.
    let fd_d = env.open_excl(b"/vol/d").unwrap();
    let d_ino = env.fstat_ino(fd_d);
    env.close(fd_d);
    env.backing.clear_logs();
    env.on_after_rename(move |vfs, t2, ctx| {
        assert_eq!(vfs.stat(t2, ctx, b"/vol/d").unwrap().ino, d_ino);
    });
    env.vfs
        .rename(&env.thread, env.fs_ctx, b"/vol/c", b"/vol/d", 0)
        .unwrap();
    env.vol_fs.reclaim_memory(&mut env.thread);
    assert_eq!(env.stat_ino(b"/vol/c"), Err(Errno::ENOENT));
    assert_eq!(env.stat_ino(b"/vol/d"), Ok(a_ino));
    assert_eq!(env.materialized_count(), 0);
    env.assert_root_synced(&[(b"d", a_ino)], 2);
}

#[test]
fn rename_race_case2_lookup_old_name_revalidate_during_window() {
    let env = TestEnv::new(true);
    let fd_a = env.open_excl(b"/vol/a").unwrap();
    let a_ino = env.fstat_ino(fd_a);
    env.close(fd_a);

    // 2a. Fresh lookup of old name during window returns the existing local dentry without
    // revalidating/purging it, so rename_inner moves it cleanly.
    env.on_after_rename(move |vfs, t2, ctx| {
        assert_eq!(vfs.stat(t2, ctx, b"/vol/a").unwrap().ino, a_ino);
    });
    env.vfs
        .rename(&env.thread, env.fs_ctx, b"/vol/a", b"/vol/b", 0)
        .unwrap();
    assert_eq!(env.stat_ino(b"/vol/a"), Err(Errno::ENOENT));
    assert_eq!(env.stat_ino(b"/vol/b"), Ok(a_ino));
    env.assert_root_synced(&[(b"b", a_ino)], 2);

    // 2b. Lookup that passed the read lock *before* rename started (paused inside
    // revalidate): revalidate returns false after backing rename, but purge_stale_subtree
    // refuses to purge the marked old name and lookup retries to see the pre-rename entry.
    let (b_in_reval_tx, b_in_reval_rx) = mpsc::channel();
    let (a_renamed_tx, a_renamed_rx) = mpsc::channel();
    let (b_done_tx, b_done_rx) = mpsc::channel();
    RaceBacking::set_hook(&env.backing.before_revalidate_hook, move || {
        b_in_reval_tx.send(()).unwrap();
        a_renamed_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    });
    let vfs = Arc::clone(&env.vfs);
    let q = Arc::clone(env.vfs.quiescence());
    let fs_ctx = env.fs_ctx;
    std::thread::scope(|s| {
        let b = s.spawn(move || {
            let res = vfs.stat(&q.register(), fs_ctx, b"/vol/b").map(|s| s.ino);
            b_done_tx.send(()).unwrap();
            res
        });
        b_in_reval_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        RaceBacking::set_hook(&env.backing.after_rename_hook, move || {
            a_renamed_tx.send(()).unwrap();
            b_done_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        });
        env.vfs
            .rename(&env.thread, env.fs_ctx, b"/vol/b", b"/vol/c", 0)
            .unwrap();
        assert_eq!(b.join().unwrap(), Ok(a_ino));
    });
    assert_eq!(env.stat_ino(b"/vol/b"), Err(Errno::ENOENT));
    assert_eq!(env.stat_ino(b"/vol/c"), Ok(a_ino));
    env.assert_root_synced(&[(b"c", a_ino)], 2);
}

#[test]
fn rename_race_case3_mutations_during_window() {
    let mut env = TestEnv::new(true);
    let fd_a = env.open_excl(b"/vol/a").unwrap();
    let a_ino = env.fstat_ino(fd_a);
    env.close(fd_a);

    // 3a. Precheck-before-create order (#1784 reviewer's race): rename finished precheck
    // before create_entry of destination started; create waits out rename and gets EEXIST.
    let create_res = second_waits_out_window(
        &env,
        &env.backing.before_rename_hook,
        |vfs, t2, ctx| open_excl_on(vfs, t2, ctx, &FdTable::new(16), b"/vol/b"),
        || {
            env.vfs
                .rename(&env.thread, env.fs_ctx, b"/vol/a", b"/vol/b", 0)
                .unwrap();
        },
    );
    assert_eq!(create_res, Err(Errno::EEXIST));
    env.assert_root_synced(&[(b"b", a_ino)], 2);

    // 3b. Create of old_name during rename window waits, then creates a fresh entry.
    let recreated_ino = second_waits_out_window(
        &env,
        &env.backing.after_rename_hook,
        |vfs, t2, ctx| {
            let fds = FdTable::new(16);
            let fd = open_excl_on(vfs, t2, ctx, &fds, b"/vol/b").unwrap();
            let ino = vfs.fstat(t2, &fds, fd).unwrap().ino;
            vfs.close(t2, &fds, fd).unwrap();
            ino
        },
        || {
            env.vfs
                .rename(&env.thread, env.fs_ctx, b"/vol/b", b"/vol/c", 0)
                .unwrap();
        },
    );
    assert_ne!(recreated_ino, a_ino);
    env.assert_root_synced(&[(b"b", recreated_ino), (b"c", a_ino)], 3);

    // 3c. Unlink of old_name during rename window waits, then sees ENOENT.
    let unlink_old = second_waits_out_window(
        &env,
        &env.backing.after_rename_hook,
        |vfs, t2, ctx| vfs.unlink(t2, ctx, b"/vol/c"),
        || {
            env.vfs
                .rename(&env.thread, env.fs_ctx, b"/vol/c", b"/vol/d", 0)
                .unwrap();
        },
    );
    assert_eq!(unlink_old, Err(Errno::ENOENT));
    env.assert_root_synced(&[(b"b", recreated_ino), (b"d", a_ino)], 3);

    // 3d. Unlink of existing new_name during replacing rename waits, then unlinks the moved file.
    let unlink_new = second_waits_out_window(
        &env,
        &env.backing.after_rename_hook,
        |vfs, t2, ctx| vfs.unlink(t2, ctx, b"/vol/b"),
        || {
            env.vfs
                .rename(&env.thread, env.fs_ctx, b"/vol/d", b"/vol/b", 0)
                .unwrap();
        },
    );
    assert_eq!(unlink_new, Ok(()));
    env.vol_fs.reclaim_memory(&mut env.thread);
    env.assert_root_synced(&[], 1);

    // 3e. Cross-directory rename: concurrent create of destination and concurrent rename of
    // source both wait out the cross-directory rename window.
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/vol/d1", 0o755)
        .unwrap();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/vol/d2", 0o755)
        .unwrap();
    let d1_ino = env.stat_ino(b"/vol/d1").unwrap();
    let d2_ino = env.stat_ino(b"/vol/d2").unwrap();
    let fd_x = env.open_excl(b"/vol/d1/x").unwrap();
    let x_ino = env.fstat_ino(fd_x);
    env.close(fd_x);

    let cross_create = second_waits_out_window(
        &env,
        &env.backing.after_rename_hook,
        |vfs, t2, ctx| open_excl_on(vfs, t2, ctx, &FdTable::new(16), b"/vol/d2/y"),
        || {
            env.vfs
                .rename(
                    &env.thread,
                    env.fs_ctx,
                    b"/vol/d1/x",
                    b"/vol/d2/y",
                    RENAME_NOREPLACE,
                )
                .unwrap();
        },
    );
    assert_eq!(cross_create, Err(Errno::EEXIST));

    let cross_rename_src = second_waits_out_window(
        &env,
        &env.backing.after_rename_hook,
        |vfs, t2, ctx| vfs.rename(t2, ctx, b"/vol/d2/y", b"/vol/d1/other", 0),
        || {
            env.vfs
                .rename(&env.thread, env.fs_ctx, b"/vol/d2/y", b"/vol/d1/z", 0)
                .unwrap();
        },
    );
    assert_eq!(cross_rename_src, Err(Errno::ENOENT));

    let d1_h = env.lookup_dir_dentry(b"d1");
    let d2_h = env.lookup_dir_dentry(b"d2");
    env.assert_dir_synced(d1_h, d1_ino, &[(b"z", x_ino)]);
    env.assert_dir_synced(d2_h, d2_ino, &[]);
    env.vol_fs.unpin_dentry(&env.thread, d1_h);
    env.vol_fs.unpin_dentry(&env.thread, d2_h);
}

#[test]
fn rename_race_crossed_ab_ba_no_deadlock() {
    let mut env = TestEnv::new(true);

    // 1. Same-directory forced interleaving: a -> b holds window while b -> a waits.
    let fd_a = env.open_excl(b"/vol/a").unwrap();
    let a_ino = env.fstat_ino(fd_a);
    env.close(fd_a);
    let fd_b = env.open_excl(b"/vol/b").unwrap();
    env.close(fd_b);

    let ba_res = second_waits_out_window(
        &env,
        &env.backing.after_rename_hook,
        |vfs, t2, ctx| vfs.rename(t2, ctx, b"/vol/b", b"/vol/a", 0),
        || {
            env.vfs
                .rename(&env.thread, env.fs_ctx, b"/vol/a", b"/vol/b", 0)
                .unwrap();
        },
    );
    assert_eq!(ba_res, Ok(()));
    env.vol_fs.reclaim_memory(&mut env.thread);
    env.assert_root_synced(&[(b"a", a_ino)], 2);

    // 2. Cross-directory forced interleaving: d1/x -> d2/y against d2/y -> d1/x.
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/vol/d1", 0o755)
        .unwrap();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/vol/d2", 0o755)
        .unwrap();
    let d1_ino = env.stat_ino(b"/vol/d1").unwrap();
    let d2_ino = env.stat_ino(b"/vol/d2").unwrap();
    let fd_x = env.open_excl(b"/vol/d1/x").unwrap();
    let x_ino = env.fstat_ino(fd_x);
    env.close(fd_x);
    let fd_y = env.open_excl(b"/vol/d2/y").unwrap();
    env.close(fd_y);

    let yx_res = second_waits_out_window(
        &env,
        &env.backing.after_rename_hook,
        |vfs, t2, ctx| vfs.rename(t2, ctx, b"/vol/d2/y", b"/vol/d1/x", 0),
        || {
            env.vfs
                .rename(&env.thread, env.fs_ctx, b"/vol/d1/x", b"/vol/d2/y", 0)
                .unwrap();
        },
    );
    assert_eq!(yx_res, Ok(()));
    let d1_h = env.lookup_dir_dentry(b"d1");
    let d2_h = env.lookup_dir_dentry(b"d2");
    env.assert_dir_synced(d1_h, d1_ino, &[(b"x", x_ino)]);
    env.assert_dir_synced(d2_h, d2_ino, &[]);
    env.vol_fs.unpin_dentry(&env.thread, d1_h);
    env.vol_fs.unpin_dentry(&env.thread, d2_h);

    // 3. Free-running barrier-synchronized crossed renames: zero deadlock across 50 rounds.
    let vfs = Arc::clone(&env.vfs);
    let q = Arc::clone(env.vfs.quiescence());
    let fs_ctx = env.fs_ctx;
    for _ in 0..50 {
        let fd = env.open_excl(b"/vol/b").unwrap();
        env.close(fd);
        let barrier = Arc::new(Barrier::new(2));
        std::thread::scope(|s| {
            let b1 = Arc::clone(&barrier);
            let v1 = Arc::clone(&vfs);
            let q1 = Arc::clone(&q);
            let h1 = s.spawn(move || {
                let t = q1.register();
                b1.wait();
                v1.rename(&t, fs_ctx, b"/vol/a", b"/vol/b", 0)
            });
            let b2 = Arc::clone(&barrier);
            let v2 = Arc::clone(&vfs);
            let q2 = Arc::clone(&q);
            let h2 = s.spawn(move || {
                let t = q2.register();
                b2.wait();
                v2.rename(&t, fs_ctx, b"/vol/b", b"/vol/a", 0)
            });
            assert_eq!(h1.join().unwrap(), Ok(()));
            assert_eq!(h2.join().unwrap(), Ok(()));
        });
        // Whichever won first, exactly one of a or b remains; normalize back to /vol/a.
        if env.stat_ino(b"/vol/a").is_err() {
            env.vfs
                .rename(&env.thread, env.fs_ctx, b"/vol/b", b"/vol/a", 0)
                .unwrap();
        }
    }
    assert!(env.backing.state.lock().unwrap().recorded_errors.is_empty());
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn rename_race_backing_error_and_panic_release_marks() {
    let mut env = TestEnv::new(true);
    let fd_a = env.open_excl(b"/vol/a").unwrap();
    let a_ino = env.fstat_ino(fd_a);
    env.close(fd_a);

    // 1. Backing error releases both marks and wakes waiters.
    env.backing.state.lock().unwrap().fail_next_rename = Some(Errno::EIO);
    let mut rename_res = None;
    let b_ino = second_waits_out_window(
        &env,
        &env.backing.before_rename_hook,
        |vfs, t2, ctx| {
            let fds = FdTable::new(16);
            let fd = open_excl_on(vfs, t2, ctx, &fds, b"/vol/b").unwrap();
            let ino = vfs.fstat(t2, &fds, fd).unwrap().ino;
            vfs.close(t2, &fds, fd).unwrap();
            ino
        },
        || {
            rename_res = Some(
                env.vfs
                    .rename(&env.thread, env.fs_ctx, b"/vol/a", b"/vol/b", 0),
            )
        },
    );
    assert_eq!(rename_res, Some(Err(Errno::EIO)));
    env.assert_root_synced(&[(b"a", a_ino), (b"b", b_ino)], 3);

    // 2. Backing panic releases both marks (and decrements dir_state.flags back to 0)
    // and wakes waiters.
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/vol/sub", 0o755)
        .unwrap();
    let fd_s = env.open_excl(b"/vol/sub/x").unwrap();
    env.close(fd_s);

    env.backing.state.lock().unwrap().panic_next_rename = true;
    let sub_h = env.lookup_dir_dentry(b"sub");
    let mut panicked = false;
    let y_ino = second_waits_out_window(
        &env,
        &env.backing.before_rename_hook,
        |vfs, t2, ctx| {
            let fds = FdTable::new(16);
            let fd = open_excl_on(vfs, t2, ctx, &fds, b"/vol/sub/y").unwrap();
            let ino = vfs.fstat(t2, &fds, fd).unwrap().ino;
            vfs.close(t2, &fds, fd).unwrap();
            ino
        },
        || {
            panicked = catch_unwind(AssertUnwindSafe(|| {
                let _ = env.vol_fs.rename(&env.thread, sub_h, b"x", sub_h, b"y", 0);
            }))
            .is_err();
        },
    );
    env.vol_fs.unpin_dentry(&env.thread, sub_h);
    assert!(panicked);
    assert_eq!(env.stat_ino(b"/vol/sub/y"), Ok(y_ino));

    // Remove sub's children and verify sub itself can be evicted (proving its
    // DentryDirState::flags pending count returned cleanly to 0).
    env.vfs
        .unlink(&env.thread, env.fs_ctx, b"/vol/sub/x")
        .unwrap();
    env.vfs
        .unlink(&env.thread, env.fs_ctx, b"/vol/sub/y")
        .unwrap();
    env.vol_fs.reclaim_memory(&mut env.thread);
    let evicted = env.vol_fs.evict_unpinned(&env.thread, 64);
    assert!(
        evicted.evicted_dentries > 0
            && !env
                .local_names(env.vol_fs.root_dentry())
                .contains_key(b"sub".as_slice()),
        "sub directory was not evicted after panicked rename (leaked pending count?)"
    );
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn rename_race_exchange_marks_same_dir_and_releases_count() {
    let mut env = TestEnv::new_with_lookup_miss(false, false);
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/vol/sub", 0o755)
        .unwrap();
    let fd_a = env.open_excl(b"/vol/sub/a").unwrap();
    let a_ino = env.fstat_ino(fd_a);
    env.close(fd_a);
    let fd_b = env.open_excl(b"/vol/sub/b").unwrap();
    let b_ino = env.fstat_ino(fd_b);
    env.close(fd_b);

    let unlink_res = second_waits_out_window(
        &env,
        &env.backing.after_rename_hook,
        |vfs, t2, ctx| vfs.unlink(t2, ctx, b"/vol/sub/b"),
        || {
            env.vfs
                .rename(
                    &env.thread,
                    env.fs_ctx,
                    b"/vol/sub/a",
                    b"/vol/sub/b",
                    RENAME_EXCHANGE,
                )
                .unwrap();
        },
    );
    assert_eq!(unlink_res, Ok(()));
    assert_eq!(env.stat_ino(b"/vol/sub/a"), Ok(b_ino));
    assert_eq!(env.stat_ino(b"/vol/sub/b"), Err(Errno::ENOENT));
    env.vfs
        .unlink(&env.thread, env.fs_ctx, b"/vol/sub/a")
        .unwrap();
    env.vol_fs.reclaim_memory(&mut env.thread);
    let _ = env.vol_fs.evict_unpinned(&env.thread, 64);
    assert!(
        !env.local_names(env.vol_fs.root_dentry())
            .contains_key(b"sub".as_slice()),
        "sub directory was not evicted after RENAME_EXCHANGE (leaked pending count?)"
    );
    assert_eq!(a_ino, 5001);
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn rename_race_dir_revalidate_preserves_cached_subtree() {
    let env = TestEnv::new(true);
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/vol/sub", 0o755)
        .unwrap();
    let sub_ino = env.stat_ino(b"/vol/sub").unwrap();
    env.vfs
        .symlink(&env.thread, env.fs_ctx, b"target", b"/vol/sub/sym")
        .unwrap();
    let sym_ino = env
        .vfs
        .lstat(&env.thread, env.fs_ctx, b"/vol/sub/sym")
        .unwrap()
        .ino;
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/vol/sub/inner", 0o755)
        .unwrap();
    let inner_ino = env.stat_ino(b"/vol/sub/inner").unwrap();

    let inner_ctx = env.vfs.create_root_fs_context(&env.thread, 0o022).unwrap();
    env.vfs
        .chdir(&env.thread, inner_ctx, b"/vol/sub/inner")
        .unwrap();

    // Part A: pre-started revalidation of `/vol/sub` hits `purge_stale_subtree` during
    // `rename("/vol/sub", "/vol/sub2")`'s backing window; children survive and lookups inside
    // `/vol/sub` keep working while `/vol/sub` is self-marked.
    let (in_reval_tx, in_reval_rx) = mpsc::channel();
    let (renamed_tx, renamed_rx) = mpsc::channel();
    let (reval_done_tx, reval_done_rx) = mpsc::channel();
    RaceBacking::set_hook(&env.backing.before_revalidate_hook, move || {
        in_reval_tx.send(()).unwrap();
        renamed_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    });
    let vfs = Arc::clone(&env.vfs);
    let q = Arc::clone(env.vfs.quiescence());
    let fs_ctx = env.fs_ctx;
    std::thread::scope(|s| {
        let reval = s.spawn(move || {
            let res = vfs
                .stat(&q.register(), fs_ctx, b"/vol/sub")
                .map(|st| st.ino);
            reval_done_tx.send(()).unwrap();
            res
        });
        in_reval_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        let vfs_child = Arc::clone(&env.vfs);
        RaceBacking::set_hook(&env.backing.after_rename_hook, move || {
            run_on_other_thread(&vfs_child, |t3| {
                assert_eq!(
                    vfs_child.lstat(t3, fs_ctx, b"/vol/sub/sym").unwrap().ino,
                    sym_ino
                );
                assert_eq!(
                    vfs_child.stat(t3, fs_ctx, b"/vol/sub/inner").unwrap().ino,
                    inner_ino
                );
            });
            renamed_tx.send(()).unwrap();
            reval_done_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        });
        env.vfs
            .rename(&env.thread, env.fs_ctx, b"/vol/sub", b"/vol/sub2", 0)
            .unwrap();
        assert_eq!(reval.join().unwrap(), Ok(sub_ino));
    });

    assert_eq!(env.stat_ino(b"/vol/sub"), Err(Errno::ENOENT));
    assert_eq!(env.stat_ino(b"/vol/sub2"), Ok(sub_ino));
    assert_eq!(
        env.vfs
            .lstat(&env.thread, env.fs_ctx, b"/vol/sub2/sym")
            .unwrap()
            .ino,
        sym_ino
    );
    assert_eq!(env.stat_ino(b"/vol/sub2/inner"), Ok(inner_ino));
    let fd1 = open_excl_on(&env.vfs, &env.thread, inner_ctx, &env.fd_table, b"probe1").unwrap();
    let probe1_ino = env.fstat_ino(fd1);
    env.close(fd1);
    assert_eq!(env.stat_ino(b"/vol/sub2/inner/probe1"), Ok(probe1_ino));

    // Part B: pre-started revalidation of `/vol/sub2` reaches `purge_stale_subtree` AFTER
    // `rename("/vol/sub2", "/vol/sub3")` has already committed locally and released all marks.
    let (in_reval2_tx, in_reval2_rx) = mpsc::channel();
    let (committed_tx, committed_rx) = mpsc::channel();
    RaceBacking::set_hook(&env.backing.before_revalidate_hook, move || {
        in_reval2_tx.send(()).unwrap();
        committed_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    });
    let vfs2 = Arc::clone(&env.vfs);
    let q2 = Arc::clone(env.vfs.quiescence());
    std::thread::scope(|s| {
        let reval = s.spawn(move || {
            vfs2.stat(&q2.register(), fs_ctx, b"/vol/sub2")
                .map(|st| st.ino)
        });
        in_reval2_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        env.vfs
            .rename(&env.thread, env.fs_ctx, b"/vol/sub2", b"/vol/sub3", 0)
            .unwrap();
        committed_tx.send(()).unwrap();
        assert_eq!(reval.join().unwrap(), Err(Errno::ENOENT));
    });

    assert_eq!(env.stat_ino(b"/vol/sub3"), Ok(sub_ino));
    assert_eq!(
        env.vfs
            .lstat(&env.thread, env.fs_ctx, b"/vol/sub3/sym")
            .unwrap()
            .ino,
        sym_ino
    );
    assert_eq!(env.stat_ino(b"/vol/sub3/inner"), Ok(inner_ino));
    let fd2 = open_excl_on(&env.vfs, &env.thread, inner_ctx, &env.fd_table, b"probe2").unwrap();
    let probe2_ino = env.fstat_ino(fd2);
    env.close(fd2);
    assert_eq!(env.stat_ino(b"/vol/sub3/inner/probe2"), Ok(probe2_ino));

    assert!(
        env.backing
            .state
            .lock()
            .unwrap()
            .local_symlinks
            .contains(&sym_ino)
    );
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/vol")
            .unwrap()
            .nlink,
        3
    );
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/vol/sub3")
            .unwrap()
            .nlink,
        3
    );
    assert_eq!(
        env.local_names(env.vol_fs.root_dentry()),
        BTreeMap::from([(b"sub3".to_vec(), sub_ino)])
    );
    assert_eq!(
        env.backing.backing_names(1),
        BTreeMap::from([(b"sub3".to_vec(), sub_ino)])
    );
    env.vfs.unpin_fs_context(&env.thread, inner_ctx);
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn rmdir_race_symlink_inside_empty_dir() {
    let mut env = TestEnv::new(true);
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/vol/empty", 0o755)
        .unwrap();
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/vol")
            .unwrap()
            .nlink,
        3
    );

    // 1. rmdir enters first; concurrent local symlink inside `/vol/empty` waits and sees ENOENT.
    let mut rmdir_res = None;
    let symlink_res = second_waits_out_window(
        &env,
        &env.backing.after_remove_hook,
        |vfs, t2, ctx| vfs.symlink(t2, ctx, b"target", b"/vol/empty/link"),
        || rmdir_res = Some(env.vfs.rmdir(&env.thread, env.fs_ctx, b"/vol/empty")),
    );
    assert_eq!(rmdir_res, Some(Ok(())));
    assert_eq!(symlink_res, Err(Errno::ENOENT));
    assert_eq!(env.stat_ino(b"/vol/empty"), Err(Errno::ENOENT));
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/vol")
            .unwrap()
            .nlink,
        2
    );
    {
        let st = env.backing.state.lock().unwrap();
        assert!(st.local_symlinks.is_empty());
        assert!(st.local_symlink_names.is_empty());
    }
    env.vol_fs.reclaim_memory(&mut env.thread);
    env.assert_root_synced(&[], 1);

    // 2. Local symlink enters first; concurrent rmdir waits and returns ENOTEMPTY.
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/vol/empty2", 0o755)
        .unwrap();
    let empty2_ino = env.stat_ino(b"/vol/empty2").unwrap();
    let mut sym_res = None;
    let rmdir2_res = second_waits_out_window(
        &env,
        &env.backing.after_create_hook,
        |vfs, t2, ctx| vfs.rmdir(t2, ctx, b"/vol/empty2"),
        || {
            sym_res =
                Some(
                    env.vfs
                        .symlink(&env.thread, env.fs_ctx, b"target", b"/vol/empty2/link"),
                );
        },
    );
    assert_eq!(sym_res, Some(Ok(())));
    assert_eq!(rmdir2_res, Err(Errno::ENOTEMPTY));
    assert_eq!(env.stat_ino(b"/vol/empty2"), Ok(empty2_ino));
    assert!(
        env.vfs
            .lstat(&env.thread, env.fs_ctx, b"/vol/empty2/link")
            .is_ok()
    );
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/vol")
            .unwrap()
            .nlink,
        3
    );
    assert_eq!(
        env.local_names(env.vol_fs.root_dentry()),
        BTreeMap::from([(b"empty2".to_vec(), empty2_ino)])
    );
    assert_eq!(
        env.backing.backing_names(1),
        BTreeMap::from([(b"empty2".to_vec(), empty2_ino)])
    );
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn rmdir_race_mount_on_empty_dir() {
    let mut env = TestEnv::new(true);
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/vol/mp", 0o755)
        .unwrap();
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/vol")
            .unwrap()
            .nlink,
        3
    );
    let child_tmpfs = TmpFs::new(
        Arc::clone(env.vfs.quiescence()),
        &env.thread,
        TmpFsConfig::default(),
        Arc::clone(env.vfs.mem_store()),
    )
    .unwrap();
    let child_fs = child_tmpfs.filesystem();

    let mut rmdir_res = None;
    let mount_res = second_waits_out_window(
        &env,
        &env.backing.after_remove_hook,
        |vfs, t2, ctx| vfs.mount_at(t2, ctx, b"/vol/mp", child_fs, MountFlags::EMPTY),
        || rmdir_res = Some(env.vfs.rmdir(&env.thread, env.fs_ctx, b"/vol/mp")),
    );
    assert_eq!(rmdir_res, Some(Ok(())));
    assert_eq!(mount_res, Err(Errno::ENOENT));
    assert_eq!(env.stat_ino(b"/vol/mp"), Err(Errno::ENOENT));
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/vol")
            .unwrap()
            .nlink,
        2
    );
    let mounts = env.vfs.mounts().list_mounts(&env.thread);
    assert_eq!(mounts.len(), 2, "unexpected mount left behind: {mounts:?}");
    env.vol_fs.reclaim_memory(&mut env.thread);
    env.assert_root_synced(&[], 1);
}

#[test]
fn rename_race_onto_empty_dir_vs_symlink_in_dest() {
    let mut env = TestEnv::new(true);
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/vol/src_dir", 0o755)
        .unwrap();
    let src_dir_ino = env.stat_ino(b"/vol/src_dir").unwrap();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/vol/empty_dst", 0o755)
        .unwrap();
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/vol")
            .unwrap()
            .nlink,
        4
    );

    let mut rename_res = None;
    let symlink_res = second_waits_out_window(
        &env,
        &env.backing.after_rename_hook,
        |vfs, t2, ctx| vfs.symlink(t2, ctx, b"target", b"/vol/empty_dst/link"),
        || {
            rename_res = Some(env.vfs.rename(
                &env.thread,
                env.fs_ctx,
                b"/vol/src_dir",
                b"/vol/empty_dst",
                0,
            ));
        },
    );
    assert_eq!(rename_res, Some(Ok(())));
    assert_eq!(symlink_res, Err(Errno::ENOENT));
    assert_eq!(env.stat_ino(b"/vol/src_dir"), Err(Errno::ENOENT));
    assert_eq!(env.stat_ino(b"/vol/empty_dst"), Ok(src_dir_ino));
    assert_eq!(
        env.vfs
            .lstat(&env.thread, env.fs_ctx, b"/vol/empty_dst/link"),
        Err(Errno::ENOENT)
    );
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/vol")
            .unwrap()
            .nlink,
        3
    );
    {
        let st = env.backing.state.lock().unwrap();
        assert!(st.local_symlinks.is_empty());
        assert!(st.local_symlink_names.is_empty());
    }
    env.vol_fs.reclaim_memory(&mut env.thread);
    env.assert_root_synced(&[(b"empty_dst", src_dir_ino)], 2);
}

#[test]
fn rename_race_dir_vs_mount_on_source_and_dest() {
    let mut env = TestEnv::new(true);
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/vol/src_dir", 0o755)
        .unwrap();
    let src_dir_ino = env.stat_ino(b"/vol/src_dir").unwrap();

    // 1. Mount on source directory being renamed: waits for rename, re-resolves path, gets ENOENT.
    let tmpfs1 = TmpFs::new(
        Arc::clone(env.vfs.quiescence()),
        &env.thread,
        TmpFsConfig::default(),
        Arc::clone(env.vfs.mem_store()),
    )
    .unwrap();
    let fs1 = tmpfs1.filesystem();
    let mut rename1_res = None;
    let mount1_res = second_waits_out_window(
        &env,
        &env.backing.after_rename_hook,
        |vfs, t2, ctx| vfs.mount_at(t2, ctx, b"/vol/src_dir", fs1, MountFlags::EMPTY),
        || {
            rename1_res = Some(env.vfs.rename(
                &env.thread,
                env.fs_ctx,
                b"/vol/src_dir",
                b"/vol/moved_dir",
                0,
            ));
        },
    );
    assert_eq!(rename1_res, Some(Ok(())));
    assert_eq!(mount1_res, Err(Errno::ENOENT));
    assert_eq!(env.stat_ino(b"/vol/src_dir"), Err(Errno::ENOENT));
    assert_eq!(env.stat_ino(b"/vol/moved_dir"), Ok(src_dir_ino));
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/vol")
            .unwrap()
            .nlink,
        3
    );
    assert_eq!(env.vfs.mounts().list_mounts(&env.thread).len(), 2);
    env.assert_root_synced(&[(b"moved_dir", src_dir_ino)], 2);

    // 2. Mount on empty destination directory being replaced: waits, re-resolves to the new
    // live `/vol/empty_dst`, mounts cleanly onto it (never onto the dead replaced dentry).
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/vol/empty_dst", 0o755)
        .unwrap();
    let tmpfs2 = TmpFs::new(
        Arc::clone(env.vfs.quiescence()),
        &env.thread,
        TmpFsConfig::default(),
        Arc::clone(env.vfs.mem_store()),
    )
    .unwrap();
    let fs2 = tmpfs2.filesystem();
    let mut rename2_res = None;
    let mount2_res = second_waits_out_window(
        &env,
        &env.backing.after_rename_hook,
        |vfs, t2, ctx| vfs.mount_at(t2, ctx, b"/vol/empty_dst", fs2, MountFlags::EMPTY),
        || {
            rename2_res = Some(env.vfs.rename(
                &env.thread,
                env.fs_ctx,
                b"/vol/moved_dir",
                b"/vol/empty_dst",
                0,
            ));
        },
    );
    assert_eq!(rename2_res, Some(Ok(())));
    assert!(mount2_res.is_ok(), "mount2_res={mount2_res:?}");
    let fd = env.open_excl(b"/vol/empty_dst/on_tmpfs").unwrap();
    env.close(fd);
    env.vfs
        .umount_at(&env.thread, env.fs_ctx, b"/vol/empty_dst")
        .unwrap();
    assert_eq!(env.vfs.mounts().list_mounts(&env.thread).len(), 2);
    assert_eq!(env.stat_ino(b"/vol/empty_dst"), Ok(src_dir_ino));
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/vol")
            .unwrap()
            .nlink,
        3
    );
    env.vol_fs.reclaim_memory(&mut env.thread);
    env.assert_root_synced(&[(b"empty_dst", src_dir_ino)], 2);
}

#[test]
fn rename_race_post_commit_revalidate_expected_seq_guard() {
    let env = TestEnv::new(true);
    let fd_a = env.open_excl(b"/vol/a").unwrap();
    let a_ino = env.fstat_ino(fd_a);
    env.close(fd_a);
    env.backing.clear_logs();

    // Thread 2 captures `child_seq` before `rename("/vol/a", "/vol/b")` starts and pauses
    // inside `revalidate`. Thread 1 completes the rename locally (bumping `dentry_seq` and
    // releasing both marks), then wakes Thread 2. `purge_stale_subtree` must see the
    // advanced `dentry_seq` and refuse to purge the renamed `/vol/b` dentry.
    let (in_reval_tx, in_reval_rx) = mpsc::channel();
    let (done_rename_tx, done_rename_rx) = mpsc::channel();
    RaceBacking::set_hook(&env.backing.before_revalidate_hook, move || {
        in_reval_tx.send(()).unwrap();
        done_rename_rx
            .recv_timeout(Duration::from_secs(10))
            .unwrap();
    });
    let vfs = Arc::clone(&env.vfs);
    let q = Arc::clone(env.vfs.quiescence());
    let fs_ctx = env.fs_ctx;
    std::thread::scope(|s| {
        let b = s.spawn(move || vfs.stat(&q.register(), fs_ctx, b"/vol/a").map(|st| st.ino));
        in_reval_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        env.vfs
            .rename(&env.thread, env.fs_ctx, b"/vol/a", b"/vol/b", 0)
            .unwrap();
        done_rename_tx.send(()).unwrap();
        assert_eq!(b.join().unwrap(), Err(Errno::ENOENT));
    });

    // Check `local_names` directly (without re-materializing via `stat`) so a spurious purge
    // of `/vol/b` is caught immediately.
    assert_eq!(
        env.local_names(env.vol_fs.root_dentry()),
        BTreeMap::from([(b"b".to_vec(), a_ino)])
    );
    assert_eq!(env.stat_ino(b"/vol/b"), Ok(a_ino));
    assert_eq!(env.materialized_count(), 0);
    env.assert_root_synced(&[(b"b", a_ino)], 2);
}

#[test]
fn remove_entry_race_prestarted_revalidate_purge_during_window() {
    let mut env = TestEnv::new(true);
    let fd = env.open_excl(b"/vol/foo").unwrap();
    let foo_ino = env.fstat_ino(fd);

    // Thread 2 passes `lookup_child_pinned`'s read lock before `unlink` starts and pauses in
    // `revalidate`. Thread 1 enters `unlink`'s backing window, wakes Thread 2 so `revalidate`
    // returns `false` and `purge_stale_subtree` runs during the window. `purge_stale_subtree`
    // must skip the marked name and return `true`, letting lookup retry and `unlink` commit.
    let (in_reval_tx, in_reval_rx) = mpsc::channel();
    let (removed_tx, removed_rx) = mpsc::channel();
    let (reval_done_tx, reval_done_rx) = mpsc::channel();
    RaceBacking::set_hook(&env.backing.before_revalidate_hook, move || {
        in_reval_tx.send(()).unwrap();
        removed_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    });
    let vfs = Arc::clone(&env.vfs);
    let q = Arc::clone(env.vfs.quiescence());
    let fs_ctx = env.fs_ctx;
    std::thread::scope(|s| {
        let b = s.spawn(move || {
            let res = vfs
                .stat(&q.register(), fs_ctx, b"/vol/foo")
                .map(|st| st.ino);
            reval_done_tx.send(()).unwrap();
            res
        });
        in_reval_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        RaceBacking::set_hook(&env.backing.after_remove_hook, move || {
            removed_tx.send(()).unwrap();
            reval_done_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        });
        env.vfs
            .unlink(&env.thread, env.fs_ctx, b"/vol/foo")
            .unwrap();
        assert_eq!(b.join().unwrap(), Ok(foo_ino));
    });

    assert_eq!(
        env.vfs.fstat(&env.thread, &env.fd_table, fd).unwrap().nlink,
        0
    );
    assert!(
        !env.backing
            .state
            .lock()
            .unwrap()
            .entry_meta
            .contains_key(&foo_ino)
    );
    env.close(fd);
    env.vol_fs.reclaim_memory(&mut env.thread);
    env.assert_root_synced(&[], 1);
}

/// A cold lookup of `path` gets a positive answer from the backing and stops before it
/// inserts the child. `between` runs, then `first` opens its backing window (`hook_slot`),
/// in which the lookup is let go and must not finish.
#[test]
fn stale_directory_with_cached_child_is_replaced_by_the_walk_that_finds_it_stale() {
    let env = TestEnv::new(true);
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/vol/sub", 0o755)
        .unwrap();
    let old = env.stat_ino(b"/vol/sub").unwrap();
    let fd = env.open_excl(b"/vol/sub/f").unwrap();
    env.close(fd);
    env.stat_ino(b"/vol/sub/f").unwrap();

    let new = env.backing.next_ino.fetch_add(1, Ordering::Relaxed);
    {
        let mut st = env.backing.state.lock().unwrap();
        let entry = st.entries.get_mut(&(1, b"sub".to_vec())).unwrap();
        assert_eq!(entry.ino, old);
        entry.ino = new;
        entry.backend_id = new;
        st.known_inos.insert(new, new);
        st.entry_meta.insert(new, None);
    }

    assert_eq!(env.stat_ino(b"/vol/sub"), Ok(new));
    assert_eq!(env.stat_ino(b"/vol/sub/f"), Err(Errno::ENOENT));
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn stale_directory_renamed_while_its_children_are_purged_is_kept() {
    let env = TestEnv::new(true);
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/vol/sub", 0o755)
        .unwrap();
    let old = env.stat_ino(b"/vol/sub").unwrap();
    let fd = env.open_excl(b"/vol/sub/f").unwrap();
    env.close(fd);
    env.stat_ino(b"/vol/sub/f").unwrap();

    let set_sub_ino = |backing: &RaceBacking, ino: u64| {
        let mut st = backing.state.lock().unwrap();
        let entry = st.entries.get_mut(&(1, b"sub".to_vec())).unwrap();
        entry.ino = ino;
        entry.backend_id = ino;
    };
    let stale = env.backing.next_ino.fetch_add(1, Ordering::Relaxed);
    set_sub_ino(&env.backing, stale);

    // Fires when the purge frees `f`, between its two phases for `sub`.
    let vfs = Arc::clone(&env.vfs);
    let fs_ctx = env.fs_ctx;
    let backing = Arc::clone(&env.backing);
    RaceBacking::set_hook(&env.backing.on_inode_free_hook, move || {
        set_sub_ino(&backing, old);
        run_on_other_thread(&vfs, |t2| {
            vfs.rename(t2, fs_ctx, b"/vol/sub", b"/vol/sub2", 0)
                .unwrap();
        });
    });

    assert_eq!(env.stat_ino(b"/vol/sub"), Err(Errno::ENOENT));
    assert!(env.backing.on_inode_free_hook.lock().unwrap().is_none());
    assert_eq!(
        env.backing.state.lock().unwrap().cached_paths.get(&old),
        Some(&(1, b"sub2".to_vec())),
        "the renamed directory's dentry was purged"
    );
    assert_eq!(env.stat_ino(b"/vol/sub2"), Ok(old));
    assert_eq!(held_lock_count(), 0);
}

fn cold_lookup_waits_out_window(
    env: &TestEnv,
    path: &'static [u8],
    hook_slot: &Mutex<Option<VoidHook>>,
    between: impl FnOnce(),
    first: impl FnOnce(),
) -> Result<u64, Errno> {
    let (looked_tx, looked_rx) = mpsc::channel();
    let (go_tx, go_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let vfs = Arc::clone(&env.vfs);
    let q = Arc::clone(env.vfs.quiescence());
    let fs_ctx = env.fs_ctx;
    RaceBacking::set_hook(&env.backing.after_lookup_hook, move || {
        looked_tx.send(()).unwrap();
        go_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    });
    std::thread::scope(|s| {
        let b = s.spawn(move || {
            let t2 = q.register();
            let out = vfs.stat(&t2, fs_ctx, path).map(|st| st.ino);
            let _ = done_tx.send(());
            out
        });
        looked_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        between();
        RaceBacking::set_hook(hook_slot, move || {
            go_tx.send(()).unwrap();
            assert_eq!(
                done_rx.recv_timeout(WINDOW),
                Err(mpsc::RecvTimeoutError::Timeout),
                "the cold lookup finished inside the backing window"
            );
        });
        first();
        b.join().unwrap()
    })
}

#[test]
fn dir_mark_race_cold_lookup_waits_for_the_directory() {
    // 1. `rmdir("/vol/d")`: a lookup holding a stale positive answer for `d/f` must not
    //    insert `f` into `d` while the backing removes `d`.
    {
        let env = TestEnv::new(false);
        env.vfs
            .mkdir(&env.thread, env.fs_ctx, b"/vol/d", 0o755)
            .unwrap();
        let d_ino = env.stat_ino(b"/vol/d").unwrap();
        env.backing.seed_regular(d_ino, b"f");
        let mut rmdir_res = None;
        let looked = cold_lookup_waits_out_window(
            &env,
            b"/vol/d/f",
            &env.backing.after_remove_hook,
            || {
                env.vfs
                    .unlink(&env.thread, env.fs_ctx, b"/vol/d/f")
                    .unwrap()
            },
            || rmdir_res = Some(env.vfs.rmdir(&env.thread, env.fs_ctx, b"/vol/d")),
        );
        assert_eq!(rmdir_res, Some(Ok(())));
        assert_eq!(looked, Err(Errno::ENOENT));
        assert_eq!(env.stat_ino(b"/vol/d"), Err(Errno::ENOENT));
        assert_eq!(env.local_names(env.vol_fs.root_dentry()), BTreeMap::new());
        assert_eq!(env.backing.backing_names(1), BTreeMap::new());
        assert!(env.backing.state.lock().unwrap().recorded_errors.is_empty());
        assert_eq!(held_lock_count(), 0);
    }

    // 2. `rename("/vol/src", "/vol/d")` replacing the empty `d`: the same lookup must not
    //    insert `f` into the replaced `d`.
    {
        let env = TestEnv::new(false);
        env.vfs
            .mkdir(&env.thread, env.fs_ctx, b"/vol/d", 0o755)
            .unwrap();
        env.vfs
            .mkdir(&env.thread, env.fs_ctx, b"/vol/src", 0o755)
            .unwrap();
        let d_ino = env.stat_ino(b"/vol/d").unwrap();
        let src_ino = env.stat_ino(b"/vol/src").unwrap();
        env.backing.seed_regular(d_ino, b"f");
        let mut rename_res = None;
        let looked = cold_lookup_waits_out_window(
            &env,
            b"/vol/d/f",
            &env.backing.after_rename_hook,
            || {
                env.vfs
                    .unlink(&env.thread, env.fs_ctx, b"/vol/d/f")
                    .unwrap()
            },
            || {
                rename_res =
                    Some(
                        env.vfs
                            .rename(&env.thread, env.fs_ctx, b"/vol/src", b"/vol/d", 0),
                    )
            },
        );
        assert_eq!(rename_res, Some(Ok(())));
        assert_eq!(looked, Err(Errno::ENOENT));
        assert_eq!(env.stat_ino(b"/vol/d"), Ok(src_ino));
        assert_eq!(env.stat_ino(b"/vol/d/f"), Err(Errno::ENOENT));
        assert_eq!(
            env.local_names(env.vol_fs.root_dentry()),
            BTreeMap::from([(b"d".to_vec(), src_ino)])
        );
        assert_eq!(
            env.backing.backing_names(1),
            BTreeMap::from([(b"d".to_vec(), src_ino)])
        );
        assert!(env.backing.state.lock().unwrap().recorded_errors.is_empty());
        assert_eq!(held_lock_count(), 0);
    }

    // 3. `rename("/vol/sub", "/vol/sub2")` moving a directory: a lookup of an existing
    //    child waits for the move and then finds the child, not `ENOENT`.
    {
        let env = TestEnv::new(false);
        env.vfs
            .mkdir(&env.thread, env.fs_ctx, b"/vol/sub", 0o755)
            .unwrap();
        let sub_ino = env.stat_ino(b"/vol/sub").unwrap();
        let f_ino = env.backing.seed_regular(sub_ino, b"f");
        let mut rename_res = None;
        let looked = cold_lookup_waits_out_window(
            &env,
            b"/vol/sub/f",
            &env.backing.after_rename_hook,
            || {},
            || {
                rename_res =
                    Some(
                        env.vfs
                            .rename(&env.thread, env.fs_ctx, b"/vol/sub", b"/vol/sub2", 0),
                    )
            },
        );
        assert_eq!(rename_res, Some(Ok(())));
        assert_eq!(looked, Ok(f_ino));
        assert_eq!(env.stat_ino(b"/vol/sub2/f"), Ok(f_ino));
        assert_eq!(env.stat_ino(b"/vol/sub"), Err(Errno::ENOENT));
        assert!(env.backing.state.lock().unwrap().recorded_errors.is_empty());
        assert_eq!(held_lock_count(), 0);
    }
}

#[test]
fn dir_mark_race_no_deadlock_scenarios() {
    let (done_tx, done_rx) = mpsc::channel();
    std::thread::spawn(move || {
        dir_mark_race_scenarios();
        let _ = done_tx.send(());
    });
    done_rx
        .recv_timeout(Duration::from_secs(120))
        .expect("a scenario panicked or did not finish: deadlock");
}

fn dir_mark_race_scenarios() {
    // 1. `rename("/vol/a/x", "/vol/b/x")` against `rmdir("/vol/a")` and `rmdir("/vol/b")`.
    {
        let env = TestEnv::new(true);
        let vfs = Arc::clone(&env.vfs);
        let q = Arc::clone(env.vfs.quiescence());
        let fs_ctx = env.fs_ctx;
        for _ in 0..10 {
            let _ = env.vfs.mkdir(&env.thread, fs_ctx, b"/vol/a", 0o755);
            let _ = env.vfs.mkdir(&env.thread, fs_ctx, b"/vol/b", 0o755);
            let fd = env.open_excl(b"/vol/a/x").unwrap();
            env.close(fd);
            let barrier = Arc::new(Barrier::new(3));
            std::thread::scope(|s| {
                let (v1, q1, b1) = (Arc::clone(&vfs), Arc::clone(&q), Arc::clone(&barrier));
                let h1 = s.spawn(move || {
                    let t = q1.register();
                    b1.wait();
                    v1.rename(&t, fs_ctx, b"/vol/a/x", b"/vol/b/x", 0)
                });
                let (v2, q2, b2) = (Arc::clone(&vfs), Arc::clone(&q), Arc::clone(&barrier));
                let h2 = s.spawn(move || {
                    let t = q2.register();
                    b2.wait();
                    v2.rmdir(&t, fs_ctx, b"/vol/a")
                });
                let (v3, q3, b3) = (Arc::clone(&vfs), Arc::clone(&q), Arc::clone(&barrier));
                let h3 = s.spawn(move || {
                    let t = q3.register();
                    b3.wait();
                    v3.rmdir(&t, fs_ctx, b"/vol/b")
                });
                let r1 = h1.join().unwrap();
                let r2 = h2.join().unwrap();
                let r3 = h3.join().unwrap();
                // Serial orders: either rename succeeded (so rmdir(b) failed ENOTEMPTY),
                // or rmdir(b) succeeded first (so rename failed ENOENT).
                if r1.is_ok() {
                    assert_eq!(r3, Err(Errno::ENOTEMPTY));
                } else {
                    assert_eq!(r3, Ok(()));
                    assert_eq!(r1, Err(Errno::ENOENT));
                    assert_eq!(r2, Err(Errno::ENOTEMPTY));
                }
            });
            let _ = env.vfs.unlink(&env.thread, fs_ctx, b"/vol/a/x");
            let _ = env.vfs.unlink(&env.thread, fs_ctx, b"/vol/b/x");
            let _ = env.vfs.rmdir(&env.thread, fs_ctx, b"/vol/a");
            let _ = env.vfs.rmdir(&env.thread, fs_ctx, b"/vol/b");
        }
        assert!(env.backing.state.lock().unwrap().recorded_errors.is_empty());
        assert_eq!(held_lock_count(), 0);
    }

    // 2. `rename("/vol/d", "/vol/e")` (directories) against `create` in `/vol/d` and `/vol/e`.
    {
        let env = TestEnv::new(true);
        let vfs = Arc::clone(&env.vfs);
        let q = Arc::clone(env.vfs.quiescence());
        let fs_ctx = env.fs_ctx;
        for _ in 0..10 {
            env.vfs
                .mkdir(&env.thread, fs_ctx, b"/vol/d", 0o755)
                .unwrap();
            env.vfs
                .mkdir(&env.thread, fs_ctx, b"/vol/e", 0o755)
                .unwrap();
            let barrier = Arc::new(Barrier::new(3));
            std::thread::scope(|s| {
                let (v1, q1, b1) = (Arc::clone(&vfs), Arc::clone(&q), Arc::clone(&barrier));
                let h1 = s.spawn(move || {
                    let t = q1.register();
                    b1.wait();
                    v1.rename(&t, fs_ctx, b"/vol/d", b"/vol/e", 0)
                });
                let (v2, q2, b2) = (Arc::clone(&vfs), Arc::clone(&q), Arc::clone(&barrier));
                let h2 = s.spawn(move || {
                    let t = q2.register();
                    b2.wait();
                    v2.symlink(&t, fs_ctx, b"t", b"/vol/d/f")
                });
                let (v3, q3, b3) = (Arc::clone(&vfs), Arc::clone(&q), Arc::clone(&barrier));
                let h3 = s.spawn(move || {
                    let t = q3.register();
                    b3.wait();
                    v3.symlink(&t, fs_ctx, b"t", b"/vol/e/g")
                });
                let _ = h1.join().unwrap();
                let _ = h2.join().unwrap();
                let _ = h3.join().unwrap();
            });
            let _ = env.vfs.unlink(&env.thread, fs_ctx, b"/vol/d/f");
            let _ = env.vfs.unlink(&env.thread, fs_ctx, b"/vol/e/f");
            let _ = env.vfs.unlink(&env.thread, fs_ctx, b"/vol/e/g");
            let _ = env.vfs.rmdir(&env.thread, fs_ctx, b"/vol/d");
            let _ = env.vfs.rmdir(&env.thread, fs_ctx, b"/vol/e");
        }
        assert!(env.backing.state.lock().unwrap().recorded_errors.is_empty());
        assert_eq!(held_lock_count(), 0);
    }

    // 3. Two renames exchanging two directories.
    {
        let env = TestEnv::new_with_lookup_miss(false, false);
        env.vfs
            .mkdir(&env.thread, env.fs_ctx, b"/vol/d1", 0o755)
            .unwrap();
        env.vfs
            .mkdir(&env.thread, env.fs_ctx, b"/vol/d2", 0o755)
            .unwrap();
        let vfs = Arc::clone(&env.vfs);
        let q = Arc::clone(env.vfs.quiescence());
        let fs_ctx = env.fs_ctx;
        for _ in 0..20 {
            let barrier = Arc::new(Barrier::new(2));
            std::thread::scope(|s| {
                let (v1, q1, b1) = (Arc::clone(&vfs), Arc::clone(&q), Arc::clone(&barrier));
                let h1 = s.spawn(move || {
                    let t = q1.register();
                    b1.wait();
                    v1.rename(&t, fs_ctx, b"/vol/d1", b"/vol/d2", RENAME_EXCHANGE)
                });
                let (v2, q2, b2) = (Arc::clone(&vfs), Arc::clone(&q), Arc::clone(&barrier));
                let h2 = s.spawn(move || {
                    let t = q2.register();
                    b2.wait();
                    v2.rename(&t, fs_ctx, b"/vol/d2", b"/vol/d1", RENAME_EXCHANGE)
                });
                assert_eq!(h1.join().unwrap(), Ok(()));
                assert_eq!(h2.join().unwrap(), Ok(()));
            });
        }
        assert!(env.backing.state.lock().unwrap().recorded_errors.is_empty());
        assert_eq!(held_lock_count(), 0);
    }
}
