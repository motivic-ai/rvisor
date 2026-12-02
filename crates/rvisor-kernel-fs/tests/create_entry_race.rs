#![forbid(unsafe_code)]

//! Deterministic interleaving tests for `Filesystem::create_entry` (and sibling
//! `remove_entry`) unlocked backing-mutation windows (issue #1653).

use core::sync::atomic::{AtomicU64, Ordering};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::{FsContext, Inode};
use rvisor_kernel_core::{Host, HostError, HostRegion, RegionId, init_host};
use rvisor_kernel_fs::{
    BackingEntry, BackingMetaExtra, CreateInodeSpec, FdTable, FileKind, FileOpContext, FileOps,
    Filesystem, FilesystemConfig, FsBacking, MountFlags, OpenFlags, S_IFDIR, S_IFLNK, S_IFMT,
    S_IFREG, Stat, TmpFs, TmpFsConfig, Vfs,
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

impl RaceTestHost {
    fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            regions: Mutex::new(HashMap::new()),
            start: Instant::now(),
        }
    }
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
        let actual_len = pages * 4096;
        let backing = vec![AlignedPage([0u8; 4096]); pages].into_boxed_slice();
        let base = backing.as_ptr() as usize;
        let id = RegionId(self.next_id.fetch_add(1, Ordering::Relaxed));
        self.regions.lock().unwrap().insert(id, backing);
        Ok(HostRegion {
            id,
            base,
            len: actual_len,
        })
    }

    fn alloc_backing(&self, len: usize) -> Result<HostRegion, HostError> {
        self.alloc_region(len)
    }

    fn map_readonly_private(
        &self,
        _source_id: u64,
        _offset: u64,
        _len: usize,
    ) -> Result<HostRegion, HostError> {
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

    fn discard_pages(
        &self,
        _region: RegionId,
        _page_offset: usize,
        _page_count: usize,
    ) -> Result<(), HostError> {
        Ok(())
    }

    fn dirty_pages(
        &self,
        _region: RegionId,
        _page_offset: usize,
        _page_count: usize,
        _bitmap_out: &mut [u64],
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

    fn write_console(&self, _bytes: &[u8]) {}
}

fn ensure_host() {
    static HOST: OnceLock<RaceTestHost> = OnceLock::new();
    let h = HOST.get_or_init(RaceTestHost::new);
    let _ = init_host(h);
}

const TEST_VOL_KIND: FileKind = FileKind::from_raw(FileKind::CUSTOM_BASE + 29);

struct SimpleVolFileOps;

impl FileOps for SimpleVolFileOps {
    fn read(&self, _ctx: &FileOpContext<'_>, _buf: &mut [u8]) -> Result<usize, Errno> {
        Ok(0)
    }

    fn write(&self, _ctx: &FileOpContext<'_>, data: &[u8]) -> Result<usize, Errno> {
        Ok(data.len())
    }

    fn stat(&self, ctx: &FileOpContext<'_>) -> Result<Stat, Errno> {
        let fs = ctx.fs.ok_or(Errno::EBADF)?;
        fs.stat_inode(ctx.inode)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EntryCreatedCall {
    parent_ino: u64,
    name: Vec<u8>,
    child_ino: u64,
    child_inode: Handle<Inode>,
}

type AfterCreateHook = Box<dyn FnOnce(u64) + Send>;
type AfterRemoveHook = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct BackingState {
    entries: HashMap<(u64, Vec<u8>), BackingEntry>,
    entry_meta: HashMap<u64, Option<Handle<Inode>>>,
    known_inos: HashMap<u64, u64>,
    created_calls: Vec<EntryCreatedCall>,
    materialized_calls: Vec<(u64, Handle<Inode>)>,
    lookup_calls: Vec<(u64, Vec<u8>)>,
    recorded_errors: Vec<String>,
}

struct RaceBacking {
    next_ino: AtomicU64,
    revalidate_enabled: bool,
    state: Mutex<BackingState>,
    after_create_hook: Mutex<Option<AfterCreateHook>>,
    after_remove_hook: Mutex<Option<AfterRemoveHook>>,
}

impl RaceBacking {
    fn new(revalidate_enabled: bool) -> Arc<Self> {
        Arc::new(Self {
            next_ino: AtomicU64::new(5000),
            revalidate_enabled,
            state: Mutex::new(BackingState::default()),
            after_create_hook: Mutex::new(None),
            after_remove_hook: Mutex::new(None),
        })
    }

    fn set_after_create_hook(&self, hook: impl FnOnce(u64) + Send + 'static) {
        *self.after_create_hook.lock().unwrap() = Some(Box::new(hook));
    }

    fn set_after_remove_hook(&self, hook: impl FnOnce() + Send + 'static) {
        *self.after_remove_hook.lock().unwrap() = Some(Box::new(hook));
    }

    fn backing_names(&self, parent_ino: u64) -> BTreeMap<Vec<u8>, u64> {
        let st = self.state.lock().unwrap();
        st.entries
            .iter()
            .filter(|((p, _), _)| *p == parent_ino)
            .map(|((_, name), entry)| (name.clone(), entry.ino))
            .collect()
    }

    fn created_calls(&self) -> Vec<EntryCreatedCall> {
        self.state.lock().unwrap().created_calls.clone()
    }

    fn materialized_calls(&self) -> Vec<(u64, Handle<Inode>)> {
        self.state.lock().unwrap().materialized_calls.clone()
    }

    fn lookup_calls(&self) -> Vec<(u64, Vec<u8>)> {
        self.state.lock().unwrap().lookup_calls.clone()
    }

    fn recorded_errors(&self) -> Vec<String> {
        self.state.lock().unwrap().recorded_errors.clone()
    }

    fn clear_logs(&self) {
        let mut st = self.state.lock().unwrap();
        st.created_calls.clear();
        st.materialized_calls.clear();
        st.lookup_calls.clear();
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

    fn revalidate(&self, _thread: &RegisteredThread, ino: u64) -> bool {
        if ino == 1 {
            return true;
        }
        let st = self.state.lock().unwrap();
        st.entries.values().any(|e| e.ino == ino)
    }

    fn lookup_with_thread(
        &self,
        _thread: &RegisteredThread,
        parent_ino: u64,
        name: &[u8],
    ) -> Result<Option<(BackingEntry, BackingMetaExtra)>, Errno> {
        assert_eq!(held_lock_count(), 0);
        let mut st = self.state.lock().unwrap();
        st.lookup_calls.push((parent_ino, name.to_vec()));
        let Some(entry) = st.entries.get(&(parent_ino, name.to_vec())).cloned() else {
            return Ok(None);
        };
        let ino = entry.ino;
        st.known_inos.insert(ino, ino);
        st.entry_meta.entry(ino).or_insert(None);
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
        _thread: &RegisteredThread,
        parent_ino: u64,
        name: &[u8],
        spec: &CreateInodeSpec,
    ) -> Result<Option<BackingEntry>, Errno> {
        assert_eq!(held_lock_count(), 0);
        let entry = {
            let mut st = self.state.lock().unwrap();
            let key = (parent_ino, name.to_vec());
            if st.entries.contains_key(&key) {
                return Err(Errno::EEXIST);
            }
            let ino = self.next_ino.fetch_add(1, Ordering::Relaxed);
            let is_reg = (spec.mode & S_IFMT) == S_IFREG;
            let is_dir = (spec.mode & S_IFMT) == S_IFDIR;
            let file_kind = if is_reg {
                TEST_VOL_KIND
            } else {
                spec.file_kind
            };
            let entry = BackingEntry {
                ino,
                mode: spec.mode,
                uid: 1000,
                gid: 1000,
                nlink: if is_dir { 2 } else { 1 },
                size: spec.size,
                rdev: spec.rdev,
                file_kind,
                backend_id: ino,
                symlink_target: spec.symlink_target.clone(),
            };
            st.entries.insert(key, entry.clone());
            st.known_inos.insert(ino, ino);
            st.entry_meta.insert(ino, None);
            entry
        };

        let hook = self.after_create_hook.lock().unwrap().take();
        if let Some(f) = hook {
            f(entry.ino);
        }
        Ok(Some(entry))
    }

    fn remove_entry_in_backing(
        &self,
        _thread: &RegisteredThread,
        parent_ino: u64,
        name: &[u8],
        _is_dir: bool,
    ) -> Result<(), Errno> {
        assert_eq!(held_lock_count(), 0);
        {
            let mut st = self.state.lock().unwrap();
            if st.entries.remove(&(parent_ino, name.to_vec())).is_none() {
                return Err(Errno::ENOENT);
            }
        }
        let hook = self.after_remove_hook.lock().unwrap().take();
        if let Some(f) = hook {
            f();
        }
        Ok(())
    }

    fn rename_entry_in_backing(
        &self,
        _thread: &RegisteredThread,
        old_parent_ino: u64,
        old_name: &[u8],
        new_parent_ino: u64,
        new_name: &[u8],
        _flags: u32,
    ) -> Result<(), Errno> {
        assert_eq!(held_lock_count(), 0);
        let mut st = self.state.lock().unwrap();
        let entry = st
            .entries
            .remove(&(old_parent_ino, old_name.to_vec()))
            .ok_or(Errno::ENOENT)?;
        st.entries
            .insert((new_parent_ino, new_name.to_vec()), entry);
        Ok(())
    }

    fn on_entry_created(
        &self,
        parent_ino: u64,
        name: &[u8],
        child_ino: u64,
        child_inode: Handle<Inode>,
        _mode: u32,
        _backend_id: u64,
    ) {
        let mut st = self.state.lock().unwrap();
        st.created_calls.push(EntryCreatedCall {
            parent_ino,
            name: name.to_vec(),
            child_ino,
            child_inode,
        });
        // Mirror VolumeFs::on_entry_created consistency invariants.
        if let Some(slot) = st.entry_meta.get_mut(&child_ino) {
            if slot.is_some() {
                st.recorded_errors.push(format!(
                    "on_entry_created called for already-materialized ino {child_ino}"
                ));
                return;
            }
            *slot = Some(child_inode);
        } else if st.known_inos.contains_key(&child_ino) {
            st.recorded_errors.push(format!(
                "on_entry_created called for previously-removed ino {child_ino}"
            ));
            return;
        }
        let matches_backing = st
            .entries
            .get(&(parent_ino, name.to_vec()))
            .is_some_and(|e| e.ino == child_ino);
        if !matches_backing {
            st.recorded_errors.push(format!(
                "on_entry_created called for ({parent_ino}, {:?}) -> {child_ino} absent in backing",
                String::from_utf8_lossy(name)
            ));
        }
    }

    fn on_entry_removed(&self, _parent_ino: u64, _name: &[u8], child_ino: u64, _is_dir: bool) {
        let mut st = self.state.lock().unwrap();
        st.entry_meta.remove(&child_ino);
    }

    fn on_inode_free_with_thread(
        &self,
        _thread: &RegisteredThread,
        ino: u64,
        inode: Handle<Inode>,
        _file_kind: FileKind,
        _backend_id: u64,
        _nlink: u32,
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

    fn local_names(
        &self,
        dir_dentry: rvisor_kernel_table::Handle<rvisor_kernel_core::kind::Dentry>,
    ) -> BTreeMap<Vec<u8>, u64> {
        self.vol_fs
            .readdir(&self.thread, dir_dentry)
            .unwrap()
            .into_iter()
            .filter(|e| e.name != b"." && e.name != b"..")
            .map(|e| (e.name, e.ino))
            .collect()
    }
}

fn run_on_other_thread<F: FnOnce(&RegisteredThread) + Send>(vfs: &Arc<Vfs>, f: F) {
    let q = Arc::clone(vfs.quiescence());
    std::thread::scope(|s| {
        s.spawn(move || {
            let t = q.register();
            f(&t);
        })
        .join()
        .unwrap();
    });
}

#[test]
fn create_entry_race_case1_concurrent_lookup() {
    let env = TestEnv::new(false);
    let vfs = Arc::clone(&env.vfs);
    let fs_ctx = env.fs_ctx;

    // 1a. open(O_CREAT | O_EXCL) raced by concurrent stat() of the same name.
    env.backing.set_after_create_hook(move |created_ino| {
        run_on_other_thread(&vfs, |t2| {
            let st = vfs.stat(t2, fs_ctx, b"/vol/foo").unwrap();
            assert_eq!(st.ino, created_ino);
        });
    });

    let fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fd_table,
            b"/vol/foo",
            OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
            0o644,
        )
        .expect("O_CREAT|O_EXCL must succeed when concurrent lookup materialized our entry");

    let fstat = env.vfs.fstat(&env.thread, &env.fd_table, fd).unwrap();
    let st = env.vfs.stat(&env.thread, env.fs_ctx, b"/vol/foo").unwrap();
    assert_eq!(fstat.ino, 5000);
    assert_eq!(st.ino, 5000);
    assert_eq!(
        env.local_names(env.vol_fs.root_dentry()),
        env.backing.backing_names(1)
    );
    assert_eq!(
        env.local_names(env.vol_fs.root_dentry()),
        BTreeMap::from([(b"foo".to_vec(), 5000)])
    );
    // Root inode + 1 file inode: no duplicate local inode allocated.
    assert_eq!(env.vol_fs.memory_stats().inode_live_rows, 2);
    assert!(env.backing.created_calls().is_empty());
    assert_eq!(env.backing.materialized_calls().len(), 1);
    assert!(env.backing.recorded_errors().is_empty());
    env.vfs.close(&env.thread, &env.fd_table, fd).unwrap();

    // 1b. mkdir, mknod, and symlink also succeed without duplicate inodes or on_entry_created.
    env.backing.clear_logs();
    let vfs2 = Arc::clone(&env.vfs);
    env.backing.set_after_create_hook(move |created_ino| {
        run_on_other_thread(&vfs2, |t2| {
            let st = vfs2.stat(t2, fs_ctx, b"/vol/sub").unwrap();
            assert_eq!(st.ino, created_ino);
        });
    });
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/vol/sub", 0o755)
        .expect("mkdir must succeed on concurrent lookup");
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/vol/sub")
            .unwrap()
            .ino,
        5001
    );
    assert_eq!(env.vol_fs.memory_stats().inode_live_rows, 3);
    assert!(env.backing.created_calls().is_empty());
    assert!(env.backing.recorded_errors().is_empty());

    let vfs3 = Arc::clone(&env.vfs);
    env.backing.set_after_create_hook(move |created_ino| {
        run_on_other_thread(&vfs3, |t2| {
            let st = vfs3.lstat(t2, fs_ctx, b"/vol/sym").unwrap();
            assert_eq!(st.ino, created_ino);
        });
    });
    env.vfs
        .symlink(&env.thread, env.fs_ctx, b"foo", b"/vol/sym")
        .expect("symlink must succeed on concurrent lookup");
    let sym_st = env.vfs.lstat(&env.thread, env.fs_ctx, b"/vol/sym").unwrap();
    assert_eq!(sym_st.ino, 5002);
    assert_eq!(sym_st.mode & S_IFMT, S_IFLNK);
    assert_eq!(env.vol_fs.memory_stats().inode_live_rows, 4);
    assert!(env.backing.created_calls().is_empty());
    assert!(env.backing.recorded_errors().is_empty());

    let vfs4 = Arc::clone(&env.vfs);
    env.backing.set_after_create_hook(move |created_ino| {
        run_on_other_thread(&vfs4, |t2| {
            let st = vfs4.stat(t2, fs_ctx, b"/vol/node").unwrap();
            assert_eq!(st.ino, created_ino);
        });
    });
    env.vfs
        .mknod(&env.thread, env.fs_ctx, b"/vol/node", S_IFREG | 0o644, 0)
        .expect("mknod must succeed on concurrent lookup");
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/vol/node")
            .unwrap()
            .ino,
        5003
    );
    assert_eq!(env.vol_fs.memory_stats().inode_live_rows, 5);
    assert!(env.backing.created_calls().is_empty());
    assert!(env.backing.recorded_errors().is_empty());
    assert_eq!(
        env.local_names(env.vol_fs.root_dentry()),
        env.backing.backing_names(1)
    );
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn create_entry_race_case2_concurrent_rename() {
    let env = TestEnv::new(false);
    let vfs = Arc::clone(&env.vfs);
    let fs_ctx = env.fs_ctx;

    // 2a. Same-directory rename /vol/foo -> /vol/bar during create_entry window.
    env.backing.set_after_create_hook(move |_created_ino| {
        run_on_other_thread(&vfs, |t2| {
            vfs.rename(t2, fs_ctx, b"/vol/foo", b"/vol/bar", 0)
                .expect("concurrent rename must succeed");
        });
    });

    let fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fd_table,
            b"/vol/foo",
            OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
            0o644,
        )
        .expect("open(O_CREAT|O_EXCL) must return descriptor for renamed file");

    let fstat = env.vfs.fstat(&env.thread, &env.fd_table, fd).unwrap();
    let bar_st = env.vfs.stat(&env.thread, env.fs_ctx, b"/vol/bar").unwrap();
    assert_eq!(fstat.ino, 5000);
    assert_eq!(bar_st.ino, 5000);
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/vol/foo")
            .unwrap_err(),
        Errno::ENOENT
    );
    assert_eq!(
        env.local_names(env.vol_fs.root_dentry()),
        env.backing.backing_names(1)
    );
    assert_eq!(
        env.local_names(env.vol_fs.root_dentry()),
        BTreeMap::from([(b"bar".to_vec(), 5000)])
    );
    // Root + single inode 5000 (no second local inode ever created).
    assert_eq!(env.vol_fs.memory_stats().inode_live_rows, 2);
    assert!(env.backing.created_calls().is_empty());
    assert_eq!(env.backing.materialized_calls().len(), 1);
    assert!(env.backing.recorded_errors().is_empty());
    env.vfs.close(&env.thread, &env.fd_table, fd).unwrap();

    // 2b. Cross-directory rename /vol/x -> /vol/sub/y during create_entry window.
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/vol/sub", 0o755)
        .unwrap();
    let sub_ino = env
        .vfs
        .stat(&env.thread, env.fs_ctx, b"/vol/sub")
        .unwrap()
        .ino;
    env.backing.clear_logs();

    let vfs2 = Arc::clone(&env.vfs);
    env.backing.set_after_create_hook(move |_created_ino| {
        run_on_other_thread(&vfs2, |t2| {
            vfs2.rename(t2, fs_ctx, b"/vol/x", b"/vol/sub/y", 0)
                .expect("cross-dir concurrent rename must succeed");
        });
    });

    let fd2 = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fd_table,
            b"/vol/x",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .expect("open(O_CREAT) must follow cross-dir renamed entry");
    let fstat2 = env.vfs.fstat(&env.thread, &env.fd_table, fd2).unwrap();
    let y_st = env
        .vfs
        .stat(&env.thread, env.fs_ctx, b"/vol/sub/y")
        .unwrap();
    assert_eq!(fstat2.ino, y_st.ino);
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/vol/x")
            .unwrap_err(),
        Errno::ENOENT
    );
    assert_eq!(
        env.local_names(env.vol_fs.root_dentry()),
        env.backing.backing_names(1)
    );
    assert_eq!(
        env.backing.backing_names(sub_ino),
        BTreeMap::from([(b"y".to_vec(), y_st.ino)])
    );
    // Root + bar + sub + y = 4 inodes total.
    assert_eq!(env.vol_fs.memory_stats().inode_live_rows, 4);
    assert!(env.backing.created_calls().is_empty());
    assert!(env.backing.recorded_errors().is_empty());
    env.vfs.close(&env.thread, &env.fd_table, fd2).unwrap();

    // 2c. Rename /vol/z -> /vol/z_moved AND another creator creates a new /vol/z in the window.
    env.backing.clear_logs();
    let vfs3 = Arc::clone(&env.vfs);
    env.backing.set_after_create_hook(move |created_ino| {
        run_on_other_thread(&vfs3, |t2| {
            vfs3.rename(t2, fs_ctx, b"/vol/z", b"/vol/z_moved", 0)
                .unwrap();
            let fds = FdTable::new(64);
            let new_fd = vfs3
                .open(
                    t2,
                    fs_ctx,
                    &fds,
                    b"/vol/z",
                    OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
                    0o644,
                )
                .unwrap();
            assert_ne!(vfs3.fstat(t2, &fds, new_fd).unwrap().ino, created_ino);
            vfs3.close(t2, &fds, new_fd).unwrap();
        });
    });
    let fd3 = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fd_table,
            b"/vol/z",
            OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
            0o644,
        )
        .expect(
            "open(O_CREAT|O_EXCL) must return our renamed file even if the old name was reused",
        );
    let z_moved_st = env
        .vfs
        .stat(&env.thread, env.fs_ctx, b"/vol/z_moved")
        .unwrap();
    let z_new_st = env.vfs.stat(&env.thread, env.fs_ctx, b"/vol/z").unwrap();
    assert_eq!(
        env.vfs.fstat(&env.thread, &env.fd_table, fd3).unwrap().ino,
        z_moved_st.ino
    );
    assert_ne!(z_moved_st.ino, z_new_st.ino);
    assert_eq!(
        env.local_names(env.vol_fs.root_dentry()),
        env.backing.backing_names(1)
    );
    // Root + bar + sub + y + z_moved + z = 6 inodes total.
    assert_eq!(env.vol_fs.memory_stats().inode_live_rows, 6);
    assert_eq!(env.backing.created_calls().len(), 1);
    assert_eq!(env.backing.created_calls()[0].child_ino, z_new_st.ino);
    assert!(env.backing.recorded_errors().is_empty());
    env.vfs.close(&env.thread, &env.fd_table, fd3).unwrap();
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn create_entry_race_case3_concurrent_unlink() {
    let mut env = TestEnv::new(false);
    let vfs = Arc::clone(&env.vfs);
    let fs_ctx = env.fs_ctx;

    // 3a. open(O_CREAT | O_EXCL) raced by concurrent unlink().
    env.backing.set_after_create_hook(move |_created_ino| {
        run_on_other_thread(&vfs, |t2| {
            vfs.unlink(t2, fs_ctx, b"/vol/foo")
                .expect("concurrent unlink must succeed");
        });
    });

    let err = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fd_table,
            b"/vol/foo",
            OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
            0o644,
        )
        .unwrap_err();
    assert_eq!(err, Errno::ENOENT);
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/vol/foo")
            .unwrap_err(),
        Errno::ENOENT
    );
    assert_eq!(
        env.local_names(env.vol_fs.root_dentry()),
        env.backing.backing_names(1)
    );
    assert!(env.local_names(env.vol_fs.root_dentry()).is_empty());
    assert!(env.backing.created_calls().is_empty());
    assert!(env.backing.recorded_errors().is_empty());
    env.vol_fs.reclaim_memory(&mut env.thread);
    // Root inode only: unlinked entry left zero live local inodes.
    assert_eq!(env.vol_fs.memory_stats().inode_live_rows, 1);

    // 3b. open(O_CREAT) without O_EXCL also returns ENOENT without looping or ghosting.
    env.backing.clear_logs();
    let vfs2 = Arc::clone(&env.vfs);
    env.backing.set_after_create_hook(move |_created_ino| {
        run_on_other_thread(&vfs2, |t2| {
            vfs2.unlink(t2, fs_ctx, b"/vol/bar")
                .expect("concurrent unlink must succeed");
        });
    });
    let err2 = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fd_table,
            b"/vol/bar",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap_err();
    assert_eq!(err2, Errno::ENOENT);
    assert!(env.local_names(env.vol_fs.root_dentry()).is_empty());
    assert!(env.backing.backing_names(1).is_empty());
    assert!(env.backing.created_calls().is_empty());
    assert!(env.backing.recorded_errors().is_empty());
    env.vol_fs.reclaim_memory(&mut env.thread);
    assert_eq!(env.vol_fs.memory_stats().inode_live_rows, 1);

    // 3c. mkdir raced by concurrent rmdir.
    env.backing.clear_logs();
    let vfs3 = Arc::clone(&env.vfs);
    env.backing.set_after_create_hook(move |_created_ino| {
        run_on_other_thread(&vfs3, |t2| {
            vfs3.rmdir(t2, fs_ctx, b"/vol/dir")
                .expect("concurrent rmdir must succeed");
        });
    });
    let err3 = env
        .vfs
        .mkdir(&env.thread, env.fs_ctx, b"/vol/dir", 0o755)
        .unwrap_err();
    assert_eq!(err3, Errno::ENOENT);
    assert!(env.local_names(env.vol_fs.root_dentry()).is_empty());
    assert!(env.backing.backing_names(1).is_empty());
    assert!(env.backing.created_calls().is_empty());
    assert!(env.backing.recorded_errors().is_empty());
    env.vol_fs.reclaim_memory(&mut env.thread);
    assert_eq!(env.vol_fs.memory_stats().inode_live_rows, 1);
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn create_entry_race_unrelated_concurrent_create_unaffected() {
    let env = TestEnv::new(false);
    let vfs = Arc::clone(&env.vfs);
    let fs_ctx = env.fs_ctx;

    env.backing.set_after_create_hook(move |_created_ino| {
        run_on_other_thread(&vfs, |t2| {
            let fds = FdTable::new(64);
            let other_fd = vfs
                .open(
                    t2,
                    fs_ctx,
                    &fds,
                    b"/vol/other",
                    OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
                    0o644,
                )
                .expect("unrelated create must succeed");
            vfs.close(t2, &fds, other_fd).unwrap();
        });
    });

    let fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fd_table,
            b"/vol/foo",
            OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
            0o644,
        )
        .expect("primary create must succeed cleanly");
    let foo_ino = env.vfs.fstat(&env.thread, &env.fd_table, fd).unwrap().ino;
    let other_ino = env
        .vfs
        .stat(&env.thread, env.fs_ctx, b"/vol/other")
        .unwrap()
        .ino;
    assert_ne!(foo_ino, other_ino);
    assert_eq!(
        env.local_names(env.vol_fs.root_dentry()),
        env.backing.backing_names(1)
    );
    assert_eq!(
        env.local_names(env.vol_fs.root_dentry()),
        BTreeMap::from([(b"foo".to_vec(), foo_ino), (b"other".to_vec(), other_ino)])
    );
    // Root + foo + other = 3 inodes total.
    assert_eq!(env.vol_fs.memory_stats().inode_live_rows, 3);
    // Both creates hit the normal fast path and called on_entry_created once each, with zero lookups.
    assert_eq!(env.backing.created_calls().len(), 2);
    assert!(env.backing.lookup_calls().is_empty());
    assert!(env.backing.recorded_errors().is_empty());
    env.vfs.close(&env.thread, &env.fd_table, fd).unwrap();
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn create_entry_race_genuine_eexist_preserved() {
    let mut env = TestEnv::new(false);
    let vfs = Arc::clone(&env.vfs);
    let fs_ctx = env.fs_ctx;

    // 1. Thread A creates foo (5000), Thread B unlinks foo (5000) and creates a NEW foo (5001).
    // Thread A sees a different inode at foo and must return genuine EEXIST.
    env.backing.set_after_create_hook(move |created_ino| {
        assert_eq!(created_ino, 5000);
        run_on_other_thread(&vfs, |t2| {
            vfs.unlink(t2, fs_ctx, b"/vol/foo").unwrap();
            let fds = FdTable::new(64);
            let fd_new = vfs
                .open(
                    t2,
                    fs_ctx,
                    &fds,
                    b"/vol/foo",
                    OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
                    0o644,
                )
                .unwrap();
            assert_eq!(vfs.fstat(t2, &fds, fd_new).unwrap().ino, 5001);
            vfs.close(t2, &fds, fd_new).unwrap();
        });
    });

    let err = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fd_table,
            b"/vol/foo",
            OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
            0o644,
        )
        .unwrap_err();
    assert_eq!(err, Errno::EEXIST);
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/vol/foo")
            .unwrap()
            .ino,
        5001
    );
    assert_eq!(
        env.local_names(env.vol_fs.root_dentry()),
        env.backing.backing_names(1)
    );
    assert_eq!(
        env.local_names(env.vol_fs.root_dentry()),
        BTreeMap::from([(b"foo".to_vec(), 5001)])
    );
    // on_entry_created was called only for 5001 (never for A's unlinked 5000).
    let created = env.backing.created_calls();
    assert_eq!(created.len(), 1);
    assert_eq!(created[0].child_ino, 5001);
    assert!(env.backing.recorded_errors().is_empty());
    env.vol_fs.reclaim_memory(&mut env.thread);
    assert_eq!(env.vol_fs.memory_stats().inode_live_rows, 2);

    // 2. Plain EEXIST when an existing entry is already present locally or in backing.
    assert_eq!(
        env.vfs.open(
            &env.thread,
            env.fs_ctx,
            &env.fd_table,
            b"/vol/foo",
            OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
            0o644,
        ),
        Err(Errno::EEXIST)
    );
    assert_eq!(
        env.vfs.mkdir(&env.thread, env.fs_ctx, b"/vol/foo", 0o755),
        Err(Errno::EEXIST)
    );
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn remove_entry_race_concurrent_revalidate_and_recreate() {
    let mut env = TestEnv::new(true);
    let fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fd_table,
            b"/vol/foo",
            OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
            0o644,
        )
        .unwrap();
    assert_eq!(
        env.vfs.fstat(&env.thread, &env.fd_table, fd).unwrap().ino,
        5000
    );
    env.vfs.close(&env.thread, &env.fd_table, fd).unwrap();

    // During unlink(/vol/foo)'s unlocked window after remove_entry_in_backing:
    // Thread B stats /vol/foo (revalidate purges stale dentry 5000) and creates a new /vol/foo (5001).
    let vfs = Arc::clone(&env.vfs);
    let fs_ctx = env.fs_ctx;
    env.backing.set_after_remove_hook(move || {
        run_on_other_thread(&vfs, |t2| {
            assert_eq!(
                vfs.stat(t2, fs_ctx, b"/vol/foo").unwrap_err(),
                Errno::ENOENT
            );
            let fds = FdTable::new(64);
            let fd_new = vfs
                .open(
                    t2,
                    fs_ctx,
                    &fds,
                    b"/vol/foo",
                    OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
                    0o644,
                )
                .unwrap();
            assert_eq!(vfs.fstat(t2, &fds, fd_new).unwrap().ino, 5001);
            vfs.close(t2, &fds, fd_new).unwrap();
        });
    });

    env.vfs
        .unlink(&env.thread, env.fs_ctx, b"/vol/foo")
        .expect("unlink must succeed without deleting the recreated entry");
    // Check local_names BEFORE calling stat so we prove the recreated dentry (5001) was
    // not wrongly unlinked locally and merely re-materialized on lookup.
    assert_eq!(
        env.local_names(env.vol_fs.root_dentry()),
        BTreeMap::from([(b"foo".to_vec(), 5001)])
    );
    assert_eq!(
        env.local_names(env.vol_fs.root_dentry()),
        env.backing.backing_names(1)
    );
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/vol/foo")
            .unwrap()
            .ino,
        5001
    );
    assert!(env.backing.recorded_errors().is_empty());
    env.vol_fs.reclaim_memory(&mut env.thread);
    assert_eq!(env.vol_fs.memory_stats().inode_live_rows, 2);

    // Also verify revalidate-only (no recreate): Thread B stats /vol/foo after
    // remove_entry_in_backing, purging the stale dentry locally; Thread A must still
    // return Ok(()) rather than bogus ENOENT.
    let vfs2 = Arc::clone(&env.vfs);
    env.backing.set_after_remove_hook(move || {
        run_on_other_thread(&vfs2, |t2| {
            assert_eq!(
                vfs2.stat(t2, fs_ctx, b"/vol/foo").unwrap_err(),
                Errno::ENOENT
            );
        });
    });
    env.vfs
        .unlink(&env.thread, env.fs_ctx, b"/vol/foo")
        .expect("unlink must still return Ok when revalidate already purged stale dentry");
    assert!(env.local_names(env.vol_fs.root_dentry()).is_empty());
    assert!(env.backing.backing_names(1).is_empty());
    assert_eq!(held_lock_count(), 0);
}
