//! `FsBacking` implementation and internal metadata/staging state for [`super::BucketFs`].

use core::sync::atomic::{AtomicU64, Ordering};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::Instant;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::{Dentry, FileContent, Inode};
use rvisor_kernel_fs::abi::{is_dir, is_reg, is_symlink};
use rvisor_kernel_fs::{
    BackingEntry, BackingMetaExtra, BackingSetattr, CreateInodeSpec, DT_DIR, DT_REG, Dirent,
    FileKind as FsFileKind, Filesystem, FsBacking, InodeMeta, Revalidated, S_IFDIR, S_IFREG,
};
use rvisor_kernel_table::{Handle, RegisteredThread};

use crate::proto::ROOT_INODE;

use super::backend::{BucketBackend, BucketError, BucketObjectMeta, BucketPin};
use super::file_ops::BucketFsRegistry;
use super::staging::StagedWriteHandle;
use super::{
    BUCKET_FILE_KIND, BucketFsConfig, BucketFsStats, child_dir_key, child_file_key,
    immediate_child_name, ms_to_ns, now_unix_ms, pack_backend_id,
};

#[derive(Clone, Debug)]
pub(super) struct NodeRecord {
    pub(super) key: String,
    pub(super) is_dir: bool,
    pub(super) backend_id: u64,
}

#[derive(Clone, Debug)]
pub(super) struct StagedFileMeta {
    pub(super) size: u64,
    pub(super) mtime_unix_ms: u64,
    pub(super) pin: Option<BucketPin>,
    pub(super) unflushed_new: bool,
}

#[derive(Clone, Debug)]
enum CachedEntryKind {
    File(BucketObjectMeta),
    Dir,
}

#[derive(Clone, Debug)]
struct CachedLookupEntry {
    expires_at: Instant,
    kind: CachedEntryKind,
}

#[derive(Clone, Debug)]
struct CachedDirListing {
    expires_at: Instant,
    /// Immediate child names mapped to `DT_REG` or `DT_DIR`.
    children: BTreeMap<String, u8>,
}

#[derive(Default)]
pub(super) struct BucketTable {
    pub(super) ino_to_node: HashMap<u64, NodeRecord>,
    pub(super) key_to_ino: HashMap<(String, bool), u64>,
    pub(super) backend_to_ino: HashMap<u64, u64>,
    pub(super) local_dirs: HashSet<String>,
    pub(super) staged_files: HashMap<String, StagedFileMeta>,
    metadata_cache: HashMap<String, CachedLookupEntry>,
    readdir_cache: HashMap<String, CachedDirListing>,
    pub(super) dir_non_empty: HashMap<u64, bool>,
}

pub(super) struct BucketFsCounters {
    pub(super) metadata_cache_hits: AtomicU64,
    pub(super) metadata_cache_misses: AtomicU64,
    pub(super) range_reads: AtomicU64,
    pub(super) staged_flushes: AtomicU64,
    pub(super) deletes: AtomicU64,
}

impl Default for BucketFsCounters {
    fn default() -> Self {
        Self {
            metadata_cache_hits: AtomicU64::new(0),
            metadata_cache_misses: AtomicU64::new(0),
            range_reads: AtomicU64::new(0),
            staged_flushes: AtomicU64::new(0),
            deletes: AtomicU64::new(0),
        }
    }
}

pub(super) struct BucketFsState {
    pub(super) mount_id: u32,
    pub(super) config: BucketFsConfig,
    pub(super) normalized_prefix: String,
    pub(super) backend: Arc<dyn BucketBackend>,
    next_ino: AtomicU64,
    next_local_token: AtomicU64,
    pub(super) table: RwLock<BucketTable>,
    pub(super) active_staged: Mutex<HashMap<u64, Vec<Weak<Mutex<StagedWriteHandle>>>>>,
    pub(super) counters: BucketFsCounters,
    pub(super) last_error: Mutex<Option<Errno>>,
}

impl BucketFsState {
    pub(super) fn new(
        mount_id: u32,
        config: BucketFsConfig,
        normalized_prefix: String,
        backend: Arc<dyn BucketBackend>,
    ) -> Self {
        let mut table = BucketTable::default();
        table.ino_to_node.insert(
            ROOT_INODE,
            NodeRecord {
                key: normalized_prefix.clone(),
                is_dir: true,
                backend_id: 0,
            },
        );
        table
            .key_to_ino
            .insert((normalized_prefix.clone(), true), ROOT_INODE);
        Self {
            mount_id,
            config,
            normalized_prefix,
            backend,
            next_ino: AtomicU64::new(ROOT_INODE + 1),
            next_local_token: AtomicU64::new(1),
            table: RwLock::new(table),
            active_staged: Mutex::new(HashMap::new()),
            counters: BucketFsCounters::default(),
            last_error: Mutex::new(None),
        }
    }

    pub(super) fn alloc_backend_id(&self) -> u64 {
        let token = self.next_local_token.fetch_add(1, Ordering::Relaxed);
        pack_backend_id(self.mount_id, token)
    }

    pub(super) fn get_or_alloc_node(
        &self,
        key: String,
        is_dir: bool,
        preferred_backend_id: Option<u64>,
    ) -> (u64, u64) {
        let mut guard = self.table.write().unwrap_or_else(|e| e.into_inner());
        if let Some(&ino) = guard.key_to_ino.get(&(key.clone(), is_dir)) {
            let mut backend_id = guard
                .ino_to_node
                .get(&ino)
                .map_or(0, |node| node.backend_id);
            if !is_dir && backend_id == 0 {
                backend_id = preferred_backend_id.unwrap_or_else(|| self.alloc_backend_id());
                if let Some(node) = guard.ino_to_node.get_mut(&ino) {
                    node.backend_id = backend_id;
                }
                guard.backend_to_ino.insert(backend_id, ino);
            } else if !is_dir
                && let Some(pref) = preferred_backend_id
                && pref != 0
                && pref != backend_id
            {
                guard.backend_to_ino.insert(pref, ino);
                if let Some(node) = guard.ino_to_node.get_mut(&ino) {
                    node.backend_id = pref;
                }
                backend_id = pref;
            }
            return (ino, backend_id);
        }
        let ino = self.next_ino.fetch_add(1, Ordering::Relaxed);
        let backend_id = if is_dir {
            0
        } else {
            preferred_backend_id
                .filter(|&b| b != 0)
                .unwrap_or_else(|| self.alloc_backend_id())
        };
        guard.key_to_ino.insert((key.clone(), is_dir), ino);
        guard.ino_to_node.insert(
            ino,
            NodeRecord {
                key,
                is_dir,
                backend_id,
            },
        );
        if backend_id != 0 {
            guard.backend_to_ino.insert(backend_id, ino);
        }
        (ino, backend_id)
    }

    pub(super) fn resolve_ino(&self, ino: u64) -> Option<NodeRecord> {
        self.table
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .ino_to_node
            .get(&ino)
            .cloned()
    }

    pub(super) fn resolve_backend_id(&self, backend_id: u64) -> Option<(u64, NodeRecord)> {
        let guard = self.table.read().unwrap_or_else(|e| e.into_inner());
        let &ino = guard.backend_to_ino.get(&backend_id)?;
        let node = guard.ino_to_node.get(&ino)?.clone();
        Some((ino, node))
    }

    pub(super) fn register_active_staged(&self, ino: u64, staged: &Arc<Mutex<StagedWriteHandle>>) {
        let mut guard = self.active_staged.lock().unwrap_or_else(|e| e.into_inner());
        let list = guard.entry(ino).or_default();
        list.retain(|w| w.strong_count() > 0);
        list.push(Arc::downgrade(staged));
    }

    pub(super) fn prune_active_staged(&self, ino: u64) {
        let mut guard = self.active_staged.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(list) = guard.get_mut(&ino) {
            list.retain(|w| w.strong_count() > 0);
            if list.is_empty() {
                guard.remove(&ino);
            }
        }
    }

    pub(super) fn active_staged_handles(&self, ino: u64) -> Vec<Arc<Mutex<StagedWriteHandle>>> {
        let mut guard = self.active_staged.lock().unwrap_or_else(|e| e.into_inner());
        let Some(list) = guard.get_mut(&ino) else {
            return Vec::new();
        };
        list.retain(|w| w.strong_count() > 0);
        list.iter().filter_map(Weak::upgrade).collect()
    }

    pub(super) fn record_error(&self, err: Errno) {
        *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(err);
    }

    pub(super) fn last_error(&self) -> Option<Errno> {
        *self.last_error.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn take_last_error(&self) -> Option<Errno> {
        self.last_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    pub(super) fn invalidate_metadata_cache(&self) {
        let mut guard = self.table.write().unwrap_or_else(|e| e.into_inner());
        guard.metadata_cache.clear();
        guard.readdir_cache.clear();
    }

    pub(super) fn stats(&self) -> BucketFsStats {
        BucketFsStats {
            metadata_cache_hits: self.counters.metadata_cache_hits.load(Ordering::Acquire),
            metadata_cache_misses: self.counters.metadata_cache_misses.load(Ordering::Acquire),
            range_reads: self.counters.range_reads.load(Ordering::Acquire),
            staged_flushes: self.counters.staged_flushes.load(Ordering::Acquire),
            deletes: self.counters.deletes.load(Ordering::Acquire),
        }
    }

    pub(super) fn cache_file_meta(&self, key: String, meta: BucketObjectMeta) {
        let ttl = self.config.metadata_ttl;
        if ttl.is_zero() {
            return;
        }
        let mut guard = self.table.write().unwrap_or_else(|e| e.into_inner());
        guard.metadata_cache.insert(
            key,
            CachedLookupEntry {
                expires_at: Instant::now() + ttl,
                kind: CachedEntryKind::File(meta),
            },
        );
    }

    pub(super) fn cache_dir(&self, dir_key: String) {
        let ttl = self.config.metadata_ttl;
        if ttl.is_zero() {
            return;
        }
        let mut guard = self.table.write().unwrap_or_else(|e| e.into_inner());
        guard.metadata_cache.insert(
            dir_key,
            CachedLookupEntry {
                expires_at: Instant::now() + ttl,
                kind: CachedEntryKind::Dir,
            },
        );
    }

    pub(super) fn get_cached_file_meta(&self, key: &str) -> Option<BucketObjectMeta> {
        let now = Instant::now();
        let guard = self.table.read().unwrap_or_else(|e| e.into_inner());
        let entry = guard.metadata_cache.get(key)?;
        if now >= entry.expires_at {
            return None;
        }
        match &entry.kind {
            CachedEntryKind::File(meta) => {
                self.counters
                    .metadata_cache_hits
                    .fetch_add(1, Ordering::AcqRel);
                Some(meta.clone())
            }
            CachedEntryKind::Dir => None,
        }
    }

    fn get_cached_dir(&self, dir_key: &str) -> bool {
        let now = Instant::now();
        let guard = self.table.read().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = guard.metadata_cache.get(dir_key) else {
            return false;
        };
        if now >= entry.expires_at {
            return false;
        }
        if matches!(entry.kind, CachedEntryKind::Dir) {
            self.counters
                .metadata_cache_hits
                .fetch_add(1, Ordering::AcqRel);
            true
        } else {
            false
        }
    }

    /// Head an object using the TTL metadata cache when fresh.
    pub(super) fn head_object_cached(&self, key: &str) -> Result<BucketObjectMeta, BucketError> {
        if let Some(meta) = self.get_cached_file_meta(key) {
            return Ok(meta);
        }
        self.counters
            .metadata_cache_misses
            .fetch_add(1, Ordering::AcqRel);
        let meta = self.backend.head_object(self.config.grant_id, key)?;
        self.cache_file_meta(key.to_owned(), meta.clone());
        Ok(meta)
    }

    /// Update local staged size while a writable handle is being written/truncated.
    pub(super) fn update_staged_size(&self, key: &str, new_len: u64) {
        let now_ms = now_unix_ms();
        let mut guard = self.table.write().unwrap_or_else(|e| e.into_inner());
        let entry = guard
            .staged_files
            .entry(key.to_owned())
            .or_insert(StagedFileMeta {
                size: new_len,
                mtime_unix_ms: now_ms,
                pin: None,
                unflushed_new: false,
            });
        entry.size = new_len;
        entry.mtime_unix_ms = now_ms;
    }

    /// Record a successful `StagedWriteHandle::flush` commit into local caches.
    pub(super) fn on_object_committed(&self, key: &str, size: u64, pin: BucketPin) {
        self.counters.staged_flushes.fetch_add(1, Ordering::AcqRel);
        let now_ms = now_unix_ms();
        let meta = BucketObjectMeta {
            key: key.to_owned(),
            size,
            pin: pin.clone(),
            last_modified_unix_ms: Some(now_ms),
        };
        let parent_dir = parent_dir_prefix(key);
        let mut guard = self.table.write().unwrap_or_else(|e| e.into_inner());
        if let Some(staged) = guard.staged_files.get_mut(key) {
            staged.size = size;
            staged.mtime_unix_ms = now_ms;
            staged.pin = Some(pin);
            staged.unflushed_new = false;
        }
        if !self.config.metadata_ttl.is_zero() {
            guard.metadata_cache.insert(
                key.to_owned(),
                CachedLookupEntry {
                    expires_at: Instant::now() + self.config.metadata_ttl,
                    kind: CachedEntryKind::File(meta),
                },
            );
        }
        guard.readdir_cache.remove(&parent_dir);
    }

    /// Clear `staged_files` entry when the last writer for `key` closes (whether flushed
    /// cleanly or abandoned after a failed final flush on a dropped handle).
    pub(super) fn clear_staged_if_last_writer(&self, ino: u64, key: &str) {
        if !self.active_staged_handles(ino).is_empty() {
            return;
        }
        let mut guard = self.table.write().unwrap_or_else(|e| e.into_inner());
        guard.staged_files.remove(key);
    }

    fn remote_dir_exists(&self, dir_key: &str) -> Result<bool, Errno> {
        if self.get_cached_dir(dir_key) {
            return Ok(true);
        }
        self.counters
            .metadata_cache_misses
            .fetch_add(1, Ordering::AcqRel);
        let page = self
            .backend
            .list_objects(self.config.grant_id, dir_key, Some("/"), None, Some(1))
            .map_err(|e| e.to_errno())?;
        let exists = !page.entries.is_empty() || !page.common_prefixes.is_empty();
        if exists {
            self.cache_dir(dir_key.to_owned());
        }
        Ok(exists)
    }

    fn list_remote_children(&self, dir_key: &str) -> Result<BTreeMap<String, u8>, Errno> {
        let now = Instant::now();
        {
            let guard = self.table.read().unwrap_or_else(|e| e.into_inner());
            if let Some(cached) = guard.readdir_cache.get(dir_key)
                && now < cached.expires_at
            {
                self.counters
                    .metadata_cache_hits
                    .fetch_add(1, Ordering::AcqRel);
                return Ok(cached.children.clone());
            }
        }
        self.counters
            .metadata_cache_misses
            .fetch_add(1, Ordering::AcqRel);

        let mut children: BTreeMap<String, u8> = BTreeMap::new();
        let mut token: Option<String> = None;
        loop {
            let page = self
                .backend
                .list_objects(
                    self.config.grant_id,
                    dir_key,
                    Some("/"),
                    token.as_deref(),
                    None,
                )
                .map_err(|e| e.to_errno())?;
            for entry in page.entries {
                if let Some(name) = immediate_child_name(dir_key, &entry.key, false) {
                    children.insert(name.to_owned(), DT_REG);
                }
            }
            for cp in page.common_prefixes {
                if let Some(name) = immediate_child_name(dir_key, &cp, true) {
                    children.insert(name.to_owned(), DT_DIR);
                }
            }
            if !page.is_truncated {
                break;
            }
            match page.next_continuation_token {
                Some(next) => token = Some(next),
                None => break,
            }
        }

        if !self.config.metadata_ttl.is_zero() {
            let mut guard = self.table.write().unwrap_or_else(|e| e.into_inner());
            guard.readdir_cache.insert(
                dir_key.to_owned(),
                CachedDirListing {
                    expires_at: Instant::now() + self.config.metadata_ttl,
                    children: children.clone(),
                },
            );
        }
        Ok(children)
    }

    fn dir_has_any_children(&self, dir_key: &str) -> Result<bool, Errno> {
        {
            let guard = self.table.read().unwrap_or_else(|e| e.into_inner());
            if guard
                .staged_files
                .keys()
                .any(|k| k.starts_with(dir_key) && k.len() > dir_key.len())
            {
                return Ok(true);
            }
            if guard
                .local_dirs
                .iter()
                .any(|d| d.starts_with(dir_key) && d.len() > dir_key.len())
            {
                return Ok(true);
            }
        }
        let page = self
            .backend
            .list_objects(self.config.grant_id, dir_key, Some("/"), None, Some(1))
            .map_err(|e| e.to_errno())?;
        Ok(!page.entries.is_empty() || !page.common_prefixes.is_empty())
    }

    pub(super) fn file_mode_full(&self) -> u32 {
        S_IFREG | (self.config.file_mode & 0o7777)
    }

    pub(super) fn dir_mode_full(&self) -> u32 {
        S_IFDIR | (self.config.dir_mode & 0o7777)
    }
}

fn parent_dir_prefix(key: &str) -> String {
    let trimmed = key.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(pos) => format!("{}/", &trimmed[..pos]),
        None => String::new(),
    }
}

// ---------------------------------------------------------------------------
// FsBacking implementation
// ---------------------------------------------------------------------------

pub(super) struct BucketFsBacking {
    pub(super) state: Arc<BucketFsState>,
    pub(super) registry: Arc<BucketFsRegistry>,
}

impl Drop for BucketFsBacking {
    fn drop(&mut self) {
        self.registry.unregister_mount(self.state.mount_id);
    }
}

impl FsBacking for BucketFsBacking {
    fn supports_lookup_miss(&self) -> bool {
        true
    }

    fn allows_namespace_mutations(&self) -> bool {
        // Keep `true` so read-only mounts reach our `*_in_backing` hooks and return
        // `Errno::EROFS` (rather than `Vfs`'s `Errno::EACCES`) even if mounted without
        // `MountFlags::RDONLY`.
        true
    }

    fn allows_hard_links(&self) -> bool {
        false
    }

    fn needs_revalidate(&self) -> bool {
        true
    }

    fn revalidate(&self, _thread: &RegisteredThread, ino: u64) -> Revalidated {
        if ino == ROOT_INODE {
            return Revalidated::Valid;
        }
        let Some(node) = self.state.resolve_ino(ino) else {
            return Revalidated::Stale;
        };
        if node.is_dir {
            {
                let guard = self.state.table.read().unwrap_or_else(|e| e.into_inner());
                if guard.local_dirs.contains(&node.key) {
                    return Revalidated::Valid;
                }
            }
            return match self.state.remote_dir_exists(&node.key) {
                Ok(true) => Revalidated::Valid,
                _ => Revalidated::Stale,
            };
        }
        {
            let guard = self.state.table.read().unwrap_or_else(|e| e.into_inner());
            if guard.staged_files.contains_key(&node.key) {
                return Revalidated::Valid;
            }
        }
        if self.state.get_cached_file_meta(&node.key).is_some() {
            return Revalidated::Valid;
        }
        // Cache expired or invalidated: mark stale so the kernel re-lookups fresh
        // metadata (picking up any size/mtime change or external deletion).
        Revalidated::Stale
    }

    fn lookup_with_thread(
        &self,
        _thread: &RegisteredThread,
        parent_ino: u64,
        name: &[u8],
    ) -> Result<Option<(BackingEntry, BackingMetaExtra)>, Errno> {
        let Ok(name_str) = core::str::from_utf8(name) else {
            return Ok(None);
        };
        if name_str.is_empty() || name_str.contains('/') {
            return Ok(None);
        }
        let Some(parent) = self.state.resolve_ino(parent_ino) else {
            return Ok(None);
        };
        if !parent.is_dir {
            return Ok(None);
        }

        let file_key = child_file_key(&parent.key, name_str);
        let dir_key = child_dir_key(&parent.key, name_str);

        // 1. Check locally staged files (V2 RW immediate visibility).
        let staged_hit = {
            let guard = self.state.table.read().unwrap_or_else(|e| e.into_inner());
            guard.staged_files.get(&file_key).cloned()
        };
        if let Some(staged) = staged_hit {
            let (ino, backend_id) = self.state.get_or_alloc_node(file_key, false, None);
            let mtime_ns = ms_to_ns(staged.mtime_unix_ms);
            return Ok(Some((
                BackingEntry {
                    ino,
                    mode: self.state.file_mode_full(),
                    uid: 0,
                    gid: 0,
                    nlink: 1,
                    size: staged.size,
                    rdev: 0,
                    file_kind: BUCKET_FILE_KIND,
                    backend_id,
                    symlink_target: None,
                },
                BackingMetaExtra {
                    atime_ns: Some(mtime_ns),
                    mtime_ns: Some(mtime_ns),
                    ctime_ns: Some(mtime_ns),
                    content: Handle::INVALID,
                    existing_inode: None,
                    evictable: Some(true),
                },
            )));
        }

        // 2. Check locally created virtual directories.
        let local_dir_hit = {
            let guard = self.state.table.read().unwrap_or_else(|e| e.into_inner());
            guard.local_dirs.contains(&dir_key)
        };
        if local_dir_hit {
            let (ino, _) = self.state.get_or_alloc_node(dir_key, true, None);
            return Ok(Some((
                BackingEntry {
                    ino,
                    mode: self.state.dir_mode_full(),
                    uid: 0,
                    gid: 0,
                    nlink: 2,
                    size: 0,
                    rdev: 0,
                    file_kind: FsFileKind::DIRECTORY,
                    backend_id: 0,
                    symlink_target: None,
                },
                BackingMetaExtra {
                    evictable: Some(true),
                    ..BackingMetaExtra::default()
                },
            )));
        }

        // 3. Probe regular object via TTL cache / `head_object`.
        match self.state.head_object_cached(&file_key) {
            Ok(meta) => {
                let (ino, backend_id) = self.state.get_or_alloc_node(file_key, false, None);
                let mtime_ns = meta.last_modified_unix_ms.map(ms_to_ns);
                return Ok(Some((
                    BackingEntry {
                        ino,
                        mode: self.state.file_mode_full(),
                        uid: 0,
                        gid: 0,
                        nlink: 1,
                        size: meta.size,
                        rdev: 0,
                        file_kind: BUCKET_FILE_KIND,
                        backend_id,
                        symlink_target: None,
                    },
                    BackingMetaExtra {
                        atime_ns: mtime_ns,
                        mtime_ns,
                        ctime_ns: mtime_ns,
                        content: Handle::INVALID,
                        existing_inode: None,
                        evictable: Some(true),
                    },
                )));
            }
            Err(BucketError::NotFound(_)) => {}
            Err(e) => return Err(e.to_errno()),
        }

        // 4. Probe virtual directory prefix via TTL cache / `list_objects(max_keys=1)`.
        if self.state.remote_dir_exists(&dir_key)? {
            let (ino, _) = self.state.get_or_alloc_node(dir_key, true, None);
            return Ok(Some((
                BackingEntry {
                    ino,
                    mode: self.state.dir_mode_full(),
                    uid: 0,
                    gid: 0,
                    nlink: 2,
                    size: 0,
                    rdev: 0,
                    file_kind: FsFileKind::DIRECTORY,
                    backend_id: 0,
                    symlink_target: None,
                },
                BackingMetaExtra {
                    evictable: Some(true),
                    ..BackingMetaExtra::default()
                },
            )));
        }

        Ok(None)
    }

    fn readdir_entries(
        &self,
        _thread: &RegisteredThread,
        dir_ino: u64,
        _cached: &[Dirent],
    ) -> Result<Option<Vec<Dirent>>, Errno> {
        let Some(dir_node) = self.state.resolve_ino(dir_ino) else {
            return Ok(None);
        };
        if !dir_node.is_dir {
            return Err(Errno::ENOTDIR);
        }
        let mut children = self.state.list_remote_children(&dir_node.key)?;

        // Overlay locally created virtual dirs and locally staged files.
        {
            let guard = self.state.table.read().unwrap_or_else(|e| e.into_inner());
            for local_dir in &guard.local_dirs {
                if let Some(name) = immediate_child_name(&dir_node.key, local_dir, true) {
                    children.insert(name.to_owned(), DT_DIR);
                }
            }
            for staged_key in guard.staged_files.keys() {
                if let Some(name) = immediate_child_name(&dir_node.key, staged_key, false) {
                    children.insert(name.to_owned(), DT_REG);
                }
            }
        }

        let mut out = Vec::with_capacity(children.len());
        for (name, d_type) in children {
            let is_dir = d_type == DT_DIR;
            let key = if is_dir {
                child_dir_key(&dir_node.key, &name)
            } else {
                child_file_key(&dir_node.key, &name)
            };
            let (ino, _) = self.state.get_or_alloc_node(key, is_dir, None);
            out.push(Dirent {
                ino,
                d_type,
                name: name.into_bytes(),
            });
        }
        Ok(Some(out))
    }

    fn prepare_regular_file(
        &self,
        _thread: &RegisteredThread,
        mode_perms: u32,
    ) -> Result<Option<(CreateInodeSpec, Handle<FileContent>)>, Errno> {
        if self.state.config.read_only {
            return Err(Errno::EROFS);
        }
        let backend_id = self.state.alloc_backend_id();
        let spec = CreateInodeSpec {
            mode: S_IFREG | (mode_perms & 0o7777),
            uid: 0,
            gid: 0,
            rdev: 0,
            file_kind: BUCKET_FILE_KIND,
            backend_id,
            size: 0,
            symlink_target: None,
            evictable: Some(true),
            explicit_ino: None,
            content: Handle::INVALID,
        };
        Ok(Some((spec, Handle::INVALID)))
    }

    fn abort_regular_file(
        &self,
        _thread: &RegisteredThread,
        spec: &CreateInodeSpec,
        _content: Handle<FileContent>,
    ) {
        let mut guard = self.state.table.write().unwrap_or_else(|e| e.into_inner());
        guard.backend_to_ino.remove(&spec.backend_id);
    }

    fn exists_in_backing(&self, parent_ino: u64, name: &[u8]) -> Result<bool, Errno> {
        let Ok(name_str) = core::str::from_utf8(name) else {
            return Ok(false);
        };
        if name_str.is_empty() || name_str.contains('/') {
            return Ok(false);
        }
        let Some(parent) = self.state.resolve_ino(parent_ino) else {
            return Ok(false);
        };
        let file_key = child_file_key(&parent.key, name_str);
        let dir_key = child_dir_key(&parent.key, name_str);
        {
            let guard = self.state.table.read().unwrap_or_else(|e| e.into_inner());
            if guard.staged_files.contains_key(&file_key) || guard.local_dirs.contains(&dir_key) {
                return Ok(true);
            }
        }
        match self.state.head_object_cached(&file_key) {
            Ok(_) => return Ok(true),
            Err(BucketError::NotFound(_)) => {}
            Err(e) => return Err(e.to_errno()),
        }
        self.state.remote_dir_exists(&dir_key)
    }

    fn prepare_dir_emptiness(&self, dir_ino: u64) -> Result<(), Errno> {
        let Some(node) = self.state.resolve_ino(dir_ino) else {
            return Ok(());
        };
        if !node.is_dir {
            return Ok(());
        }
        let non_empty = self.state.dir_has_any_children(&node.key)?;
        let mut guard = self.state.table.write().unwrap_or_else(|e| e.into_inner());
        guard.dir_non_empty.insert(dir_ino, non_empty);
        Ok(())
    }

    fn dir_has_live_backing_children(&self, dir_ino: u64) -> Result<bool, Errno> {
        let guard = self.state.table.read().unwrap_or_else(|e| e.into_inner());
        Ok(guard.dir_non_empty.get(&dir_ino).copied().unwrap_or(false))
    }

    fn has_backing_mutations(&self) -> bool {
        true
    }

    fn create_entry_in_backing(
        &self,
        _thread: &RegisteredThread,
        parent_ino: u64,
        name: &[u8],
        spec: &CreateInodeSpec,
    ) -> Result<Option<BackingEntry>, Errno> {
        if self.state.config.read_only {
            return Err(Errno::EROFS);
        }
        if is_symlink(spec.mode) {
            return Err(Errno::EOPNOTSUPP);
        }
        let name_str = core::str::from_utf8(name).map_err(|_| Errno::EINVAL)?;
        if name_str.is_empty() || name_str.contains('/') {
            return Err(Errno::EINVAL);
        }
        let parent = self.state.resolve_ino(parent_ino).ok_or(Errno::ENOENT)?;
        if !parent.is_dir {
            return Err(Errno::ENOTDIR);
        }

        if is_reg(spec.mode) {
            let file_key = child_file_key(&parent.key, name_str);
            let preferred = (spec.backend_id != 0).then_some(spec.backend_id);
            let (ino, backend_id) =
                self.state
                    .get_or_alloc_node(file_key.clone(), false, preferred);
            let now_ms = now_unix_ms();
            {
                let mut guard = self.state.table.write().unwrap_or_else(|e| e.into_inner());
                guard.staged_files.insert(
                    file_key,
                    StagedFileMeta {
                        size: 0,
                        mtime_unix_ms: now_ms,
                        pin: None,
                        unflushed_new: true,
                    },
                );
                guard.readdir_cache.remove(&parent.key);
            }
            return Ok(Some(BackingEntry {
                ino,
                mode: self.state.file_mode_full(),
                uid: spec.uid,
                gid: spec.gid,
                nlink: 1,
                size: 0,
                rdev: 0,
                file_kind: BUCKET_FILE_KIND,
                backend_id,
                symlink_target: None,
            }));
        }

        if is_dir(spec.mode) {
            let dir_key = child_dir_key(&parent.key, name_str);
            let (ino, _) = self.state.get_or_alloc_node(dir_key.clone(), true, None);
            {
                let mut guard = self.state.table.write().unwrap_or_else(|e| e.into_inner());
                guard.local_dirs.insert(dir_key);
                guard.readdir_cache.remove(&parent.key);
            }
            return Ok(Some(BackingEntry {
                ino,
                mode: self.state.dir_mode_full(),
                uid: spec.uid,
                gid: spec.gid,
                nlink: 2,
                size: 0,
                rdev: 0,
                file_kind: FsFileKind::DIRECTORY,
                backend_id: 0,
                symlink_target: None,
            }));
        }

        Err(Errno::EOPNOTSUPP)
    }

    fn remove_entry_in_backing(
        &self,
        _thread: &RegisteredThread,
        parent_ino: u64,
        name: &[u8],
        is_dir: bool,
    ) -> Result<(), Errno> {
        if self.state.config.read_only {
            return Err(Errno::EROFS);
        }
        let name_str = core::str::from_utf8(name).map_err(|_| Errno::EINVAL)?;
        let parent = self.state.resolve_ino(parent_ino).ok_or(Errno::ENOENT)?;

        if is_dir {
            let dir_key = child_dir_key(&parent.key, name_str);
            if self.state.dir_has_any_children(&dir_key)? {
                return Err(Errno::ENOTEMPTY);
            }
            let mut guard = self.state.table.write().unwrap_or_else(|e| e.into_inner());
            guard.local_dirs.remove(&dir_key);
            guard.metadata_cache.remove(&dir_key);
            guard.readdir_cache.remove(&dir_key);
            guard.readdir_cache.remove(&parent.key);
            return Ok(());
        }

        let file_key = child_file_key(&parent.key, name_str);
        let was_unflushed_new = {
            let guard = self.state.table.read().unwrap_or_else(|e| e.into_inner());
            guard
                .staged_files
                .get(&file_key)
                .is_some_and(|s| s.unflushed_new)
        };
        match self
            .state
            .backend
            .delete_object(self.state.config.grant_id, &file_key)
        {
            Ok(()) => {
                self.state.counters.deletes.fetch_add(1, Ordering::AcqRel);
            }
            Err(BucketError::NotFound(_)) if was_unflushed_new => {}
            Err(e) => return Err(e.to_errno()),
        }
        let mut guard = self.state.table.write().unwrap_or_else(|e| e.into_inner());
        guard.staged_files.remove(&file_key);
        guard.metadata_cache.remove(&file_key);
        guard.readdir_cache.remove(&parent.key);
        Ok(())
    }

    fn rename_entry_in_backing(
        &self,
        _thread: &RegisteredThread,
        _old_parent_ino: u64,
        _old_name: &[u8],
        _new_parent_ino: u64,
        _new_name: &[u8],
        _flags: u32,
    ) -> Result<(), Errno> {
        if self.state.config.read_only {
            return Err(Errno::EROFS);
        }
        Err(Errno::EOPNOTSUPP)
    }

    fn setattr_in_backing(
        &self,
        _thread: &RegisteredThread,
        ino: u64,
        attr: &BackingSetattr,
    ) -> Result<(), Errno> {
        if self.state.config.read_only {
            return Err(Errno::EROFS);
        }
        let Some(new_len) = attr.size else {
            return Ok(());
        };
        let node = self.state.resolve_ino(ino).ok_or(Errno::ENOENT)?;
        if node.is_dir {
            return Err(Errno::EISDIR);
        }

        let active = self.state.active_staged_handles(ino);
        if !active.is_empty() {
            for handle in &active {
                let mut guard = handle.lock().unwrap_or_else(|e| e.into_inner());
                guard.truncate(new_len)?;
            }
            self.state.update_staged_size(&node.key, new_len);
            return Ok(());
        }

        if new_len == 0 {
            if self
                .registry
                .has_existing_unstaged_open(self.state.mount_id, ino)
            {
                return Err(Errno::EOPNOTSUPP);
            }
            let is_unflushed_new = {
                let guard = self.state.table.read().unwrap_or_else(|e| e.into_inner());
                guard
                    .staged_files
                    .get(&node.key)
                    .is_some_and(|s| s.unflushed_new)
            };
            if is_unflushed_new {
                self.state.update_staged_size(&node.key, 0);
                return Ok(());
            }
            let empty_file = match self.state.config.staging_dir.as_deref() {
                Some(dir) => tempfile::tempfile_in(dir),
                None => tempfile::tempfile(),
            }
            .map_err(|_| Errno::EIO)?;
            let pin = self
                .state
                .backend
                .put_object_fd(self.state.config.grant_id, &node.key, &empty_file, 0, 0)
                .map_err(|e| e.to_errno())?;
            self.state.on_object_committed(&node.key, 0, pin);
            self.state.clear_staged_if_last_writer(ino, &node.key);
            return Ok(());
        }

        let current_len = {
            let guard = self.state.table.read().unwrap_or_else(|e| e.into_inner());
            guard.staged_files.get(&node.key).map(|s| s.size)
        };
        let current_len = match current_len {
            Some(sz) => sz,
            None => {
                self.state
                    .head_object_cached(&node.key)
                    .map_err(|e| e.to_errno())?
                    .size
            }
        };
        if new_len == current_len {
            Ok(())
        } else {
            Err(Errno::EOPNOTSUPP)
        }
    }

    fn truncate_inode(
        &self,
        _thread: &RegisteredThread,
        fs: &Filesystem,
        inode: Handle<Inode>,
        _ino: u64,
        _backend_id: u64,
        new_len: u64,
    ) -> Result<bool, Errno> {
        let now_ns = ms_to_ns(now_unix_ms());
        fs.update_inode_meta(inode, |m| {
            m.size = new_len;
            m.mtime_ns = now_ns;
            m.ctime_ns = now_ns;
        })?;
        Ok(true)
    }

    fn on_metadata_changed(
        &self,
        _thread: &RegisteredThread,
        _fs: &Filesystem,
        _ino: u64,
        _dentry: Option<Handle<Dentry>>,
        _meta: &InodeMeta,
    ) {
    }
}
