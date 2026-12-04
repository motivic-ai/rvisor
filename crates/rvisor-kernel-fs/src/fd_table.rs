//! Per-process / shareable (`CLONE_FILES`) file descriptor table backed by
//! `rvisor_kernel_table::SparseRadixArray`.
//!
//! # Concurrency & performance (Spike 1)
//! - **Hot path (`get_and_pin`):** completely lock-free! Reads the `AtomicHandle<FileDescription>`
//!   directly out of `SparseRadixArray` under an `OnlinePin` and pins the `FileDescription` via
//!   its cache-line-padded atomic pin word (**181.9x** faster than `Arc<RwLock<Vec>>` on
//!   disjoint FDs in Spike 1).
//! - **Mutation path (`alloc_fd`, `install_at`, `dup2`, `dup3`, `close`, `close_on_exec`):**
//!   serialized under `GlobalLock::new(LockLevel::FdTable)` (level 60).
//! - **No release under lock:** `close`, `dup2`/`dup3` replacement, and `close_on_exec`
//!   ALWAYS drop the `FdTable` lock BEFORE returning removed `Handle<FileDescription>`s so
//!   `FileOps::flush` / `release` / `unpin_dentry` never run inside `LockLevel::FdTable`.
//! - **Sparse high-FD support:** tracks `active_chunks: BTreeSet<u32>` so `close_on_exec`
//!   and `clone_table` (`fork`) touch only populated chunks even after `dup2(3, 1_000_000)`.

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::FileDescription;
use rvisor_kernel_core::{HostError, LockLevel};
use rvisor_kernel_table::{
    AtomicHandle, GlobalLock, Handle, RegisteredThread, SparseRadixArray, define_atomic_row,
};

use crate::abi::{FD_CLOEXEC, O_CLOEXEC};
use crate::file::{ExternalPin, FileDescriptionTable, PinnedFile};

/// Leaf chunk shift (`2^8 = 256` slots * `16 B` = 1 exact 4 KiB page per populated chunk).
const FD_CHUNK_SHIFT: u32 = 8;
const FD_CHUNK_LEN: u32 = 1 << FD_CHUNK_SHIFT;

/// Default `RLIMIT_NOFILE` soft ceiling.
pub const DEFAULT_NOFILE_LIMIT: u32 = 1024;

/// Absolute maximum FD index supported by `SparseRadixArray` (`65536 * 256 = 16_777_216`).
pub const MAX_FD_LIMIT: u32 = 16_777_216;

define_atomic_row! {
    /// Single 16-byte lock-free FD table slot stored inside `SparseRadixArray`.
    #[derive(Debug)]
    pub struct AtomicFdSlot {
        /// Open file description handle (`Handle::INVALID` when closed).
        pub file: AtomicHandle<FileDescription>,
        /// Per-descriptor flags (`FD_CLOEXEC`).
        pub fd_flags: AtomicU32,
        pub _pad: AtomicU32,
    }
}

struct FdTableMeta {
    nofile_limit: u32,
    min_free_hint: u32,
    open_count: usize,
    /// Map from populated chunk index -> live FD count inside that chunk, keeping
    /// `close_on_exec` and `fork` O(populated_chunks) and allowing O(1) pruning in
    /// `remove_fd` when the last FD in a chunk closes.
    active_chunks: BTreeMap<u32, u16>,
}

static NEXT_FD_TABLE_ID: AtomicU64 = AtomicU64::new(1);

/// Shareable (`Arc<FdTable>` for `CLONE_FILES`) process file descriptor table.
pub struct FdTable {
    id: u64,
    slots: SparseRadixArray<AtomicFdSlot>,
    lock: GlobalLock,
    meta: Mutex<FdTableMeta>,
}

impl FdTable {
    /// Create a new empty [`FdTable`] with `nofile_limit` (clamped to `1..=MAX_FD_LIMIT`).
    pub fn new(nofile_limit: u32) -> Arc<Self> {
        let limit = nofile_limit.clamp(1, MAX_FD_LIMIT);
        Arc::new(Self {
            id: NEXT_FD_TABLE_ID.fetch_add(1, Ordering::Relaxed),
            slots: SparseRadixArray::new(FD_CHUNK_SHIFT),
            lock: GlobalLock::new(LockLevel::FdTable),
            meta: Mutex::new(FdTableMeta {
                nofile_limit: limit,
                min_free_hint: 0,
                open_count: 0,
                active_chunks: BTreeMap::new(),
            }),
        })
    }

    /// Create a new empty [`FdTable`] with [`DEFAULT_NOFILE_LIMIT`].
    pub fn with_default_limit() -> Arc<Self> {
        Self::new(DEFAULT_NOFILE_LIMIT)
    }

    /// Sandbox-unique id; owns this table's POSIX record locks (Linux `files_struct`).
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Current `RLIMIT_NOFILE` ceiling.
    pub fn nofile_limit(&self) -> u32 {
        self.meta.lock().unwrap().nofile_limit
    }

    /// Update `RLIMIT_NOFILE` ceiling.
    pub fn set_nofile_limit(&self, new_limit: u32) -> Result<(), Errno> {
        if new_limit == 0 || new_limit > MAX_FD_LIMIT {
            return Err(Errno::EINVAL);
        }
        let _guard = self.lock.write();
        self.meta.lock().unwrap().nofile_limit = new_limit;
        Ok(())
    }

    /// Number of currently open descriptors in this table.
    pub fn open_count(&self) -> usize {
        self.meta.lock().unwrap().open_count
    }

    /// Number of sparse chunks currently containing at least one open descriptor.
    pub fn active_chunk_count(&self) -> usize {
        self.meta.lock().unwrap().active_chunks.len()
    }

    /// Total `Host`-allocated bytes backing this table's sparse radix array.
    pub fn allocated_bytes(&self) -> usize {
        self.slots.allocated_bytes()
    }

    /// Snapshot all currently open `(fd, Handle<FileDescription>)` pairs in ascending FD order
    /// (used by `/proc/<pid>/fd` enumeration).
    pub fn list_open_fds(&self) -> Vec<(u32, Handle<FileDescription>)> {
        let _guard = self.lock.read();
        let meta = self.meta.lock().unwrap();
        let mut out = Vec::with_capacity(meta.open_count);
        for &chunk_idx in meta.active_chunks.keys() {
            let base = chunk_idx << FD_CHUNK_SHIFT;
            for offset in 0..FD_CHUNK_LEN {
                let fd = base + offset;
                let Some(slot) = self.slots.get(fd) else {
                    break;
                };
                let h = slot.file.load(Ordering::Acquire);
                if h.is_valid() {
                    out.push((fd, h));
                }
            }
        }
        out
    }

    // -----------------------------------------------------------------------
    // Lock-free hot path: `get_and_pin`
    // -----------------------------------------------------------------------

    /// Lock-free lookup and external pin of descriptor `fd` (Linux `fget()` semantics).
    ///
    /// Acquires **zero** locks; safely retries if racing with `dup2` or returns `EBADF`
    /// if `fd` is closed or concurrently closed.
    /// At the description's external pin limit, lookup returns `EMFILE` and leaves the
    /// descriptor open. Raising `RLIMIT_NOFILE` does not increase this per-description limit.
    #[inline]
    pub fn get_and_pin(
        &self,
        thread: &RegisteredThread,
        files: &FileDescriptionTable,
        fd: u32,
    ) -> Result<PinnedFile, Errno> {
        let pin = thread.pin();
        let slot = self.slots.get(fd).ok_or(Errno::EBADF)?;
        loop {
            let h = slot.file.load(Ordering::Acquire);
            if !h.is_valid() {
                return Err(Errno::EBADF);
            }
            match files.try_pin_external_nonzero(&pin, h) {
                ExternalPin::Pinned => return Ok(PinnedFile(h)),
                ExternalPin::Full => return Err(Errno::EMFILE),
                ExternalPin::Gone => {}
            }
            // Racing close or dup2 killed `h`: check whether the slot was replaced.
            let again = slot.file.load(Ordering::Acquire);
            if again == h || !again.is_valid() {
                return Err(Errno::EBADF);
            }
        }
    }

    /// Read the slot without a pin for comparison with a description the caller already holds.
    pub(crate) fn file_at(&self, fd: u32) -> Option<Handle<FileDescription>> {
        let file = self.slots.get(fd)?.file.load(Ordering::Acquire);
        file.is_valid().then_some(file)
    }

    /// Read per-descriptor flags (`FD_CLOEXEC`) for `fd` (`fcntl(F_GETFD)`).
    pub fn get_fd_flags(&self, fd: u32) -> Result<u32, Errno> {
        let _guard = self.lock.read();
        let slot = self.slots.get(fd).ok_or(Errno::EBADF)?;
        if !slot.file.load(Ordering::Acquire).is_valid() {
            return Err(Errno::EBADF);
        }
        Ok(slot.fd_flags.load(Ordering::Acquire) & FD_CLOEXEC)
    }

    /// Update per-descriptor flags (`FD_CLOEXEC`) for `fd` (`fcntl(F_SETFD)`).
    pub fn set_fd_flags(&self, fd: u32, flags: u32) -> Result<(), Errno> {
        let _guard = self.lock.write();
        let slot = self.slots.get(fd).ok_or(Errno::EBADF)?;
        if !slot.file.load(Ordering::Acquire).is_valid() {
            return Err(Errno::EBADF);
        }
        slot.fd_flags.store(flags & FD_CLOEXEC, Ordering::Release);
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Allocation, dup / dup2 / dup3, close, close_on_exec, fork clone
    // -----------------------------------------------------------------------

    /// Install `file` (caller transfers its `+1` external pin to the table) into the
    /// lowest available descriptor `>= 0` below `RLIMIT_NOFILE`.
    pub fn alloc_fd(&self, file: Handle<FileDescription>, cloexec: bool) -> Result<u32, Errno> {
        self.alloc_fd_from(0, file, cloexec)
    }

    /// Install `file` (caller transfers its `+1` external pin to the table) into the
    /// lowest available descriptor `>= min_fd` below `RLIMIT_NOFILE`.
    pub fn alloc_fd_from(
        &self,
        min_fd: u32,
        file: Handle<FileDescription>,
        cloexec: bool,
    ) -> Result<u32, Errno> {
        debug_assert!(file.is_valid());
        let _guard = self.lock.write();
        let mut meta = self.meta.lock().unwrap();
        if min_fd >= meta.nofile_limit {
            return Err(Errno::EMFILE);
        }
        let start = min_fd.max(meta.min_free_hint);
        let fd = self.find_free_fd_locked(start, meta.nofile_limit)?;
        let slot = self.slots.get_or_alloc(fd).map_err(HostError::to_errno)?;
        let fd_flags = if cloexec { FD_CLOEXEC } else { 0 };
        slot.fd_flags.store(fd_flags, Ordering::Relaxed);
        slot.file.store(file, Ordering::Release);

        meta.open_count += 1;
        *meta.active_chunks.entry(fd >> FD_CHUNK_SHIFT).or_insert(0) += 1;
        if min_fd == 0 && fd == meta.min_free_hint {
            meta.min_free_hint = fd.saturating_add(1);
        }
        Ok(fd)
    }

    /// Install `file` (caller transfers `+1` external pin) directly at `target_fd`,
    /// returning any previously open `Handle<FileDescription>` that was replaced so
    /// the caller can unpin/release it **outside** `LockLevel::FdTable`.
    pub fn install_at(
        &self,
        target_fd: u32,
        file: Handle<FileDescription>,
        cloexec: bool,
    ) -> Result<Option<Handle<FileDescription>>, Errno> {
        debug_assert!(file.is_valid());
        let _guard = self.lock.write();
        let mut meta = self.meta.lock().unwrap();
        if target_fd >= meta.nofile_limit {
            return Err(Errno::EBADF);
        }
        let slot = self
            .slots
            .get_or_alloc(target_fd)
            .map_err(HostError::to_errno)?;
        let fd_flags = if cloexec { FD_CLOEXEC } else { 0 };
        let prev = slot.file.load(Ordering::Relaxed);
        slot.fd_flags.store(fd_flags, Ordering::Relaxed);
        slot.file.store(file, Ordering::Release);

        let replaced = if prev.is_valid() {
            Some(prev)
        } else {
            meta.open_count += 1;
            *meta
                .active_chunks
                .entry(target_fd >> FD_CHUNK_SHIFT)
                .or_insert(0) += 1;
            None
        };
        Ok(replaced)
    }

    /// Duplicate `old_fd` into the lowest available descriptor `>= min_fd` (`dup` / `F_DUPFD`).
    pub fn dup_from(
        &self,
        thread: &RegisteredThread,
        files: &FileDescriptionTable,
        old_fd: u32,
        min_fd: u32,
        cloexec: bool,
    ) -> Result<u32, Errno> {
        let _guard = self.lock.write();
        let mut meta = self.meta.lock().unwrap();
        if min_fd >= meta.nofile_limit {
            return Err(Errno::EINVAL);
        }
        let old_slot = self.slots.get(old_fd).ok_or(Errno::EBADF)?;
        let file = old_slot.file.load(Ordering::Acquire);
        if !file.is_valid() {
            return Err(Errno::EBADF);
        }

        let start = min_fd.max(meta.min_free_hint);
        let new_fd = self.find_free_fd_locked(start, meta.nofile_limit)?;
        {
            let pin = thread.pin();
            match files.try_pin_external_nonzero(&pin, file) {
                ExternalPin::Pinned => {}
                ExternalPin::Full => return Err(Errno::EMFILE),
                ExternalPin::Gone => return Err(Errno::EBADF),
            }
        }
        let new_slot = match self.slots.get_or_alloc(new_fd) {
            Ok(s) => s,
            Err(e) => {
                let pin = thread.pin();
                let _ = files.unpin_external(&pin, file);
                return Err(e.to_errno());
            }
        };
        new_slot
            .fd_flags
            .store(if cloexec { FD_CLOEXEC } else { 0 }, Ordering::Relaxed);
        new_slot.file.store(file, Ordering::Release);

        meta.open_count += 1;
        *meta
            .active_chunks
            .entry(new_fd >> FD_CHUNK_SHIFT)
            .or_insert(0) += 1;
        if min_fd == 0 && new_fd == meta.min_free_hint {
            meta.min_free_hint = new_fd.saturating_add(1);
        }
        Ok(new_fd)
    }

    /// Duplicate `old_fd` onto `new_fd` (`dup2` semantics).
    ///
    /// Returns `(new_fd, replaced_file)` — caller MUST unpin/release `replaced_file`
    /// (if `Some`) **outside** `LockLevel::FdTable`.
    /// If `old_fd == new_fd`, validates `old_fd` is open and returns `Ok((new_fd, None))`
    /// without clearing `FD_CLOEXEC`.
    pub fn dup2(
        &self,
        thread: &RegisteredThread,
        files: &FileDescriptionTable,
        old_fd: u32,
        new_fd: u32,
    ) -> Result<(u32, Option<Handle<FileDescription>>), Errno> {
        self.dup2_or_dup3(thread, files, old_fd, new_fd, false, false)
    }

    /// Duplicate `old_fd` onto `new_fd` with flags (`dup3` semantics).
    ///
    /// Rejects `old_fd == new_fd` and any flags outside `O_CLOEXEC` with `EINVAL`.
    pub fn dup3(
        &self,
        thread: &RegisteredThread,
        files: &FileDescriptionTable,
        old_fd: u32,
        new_fd: u32,
        flags: u32,
    ) -> Result<(u32, Option<Handle<FileDescription>>), Errno> {
        if (flags & !O_CLOEXEC) != 0 {
            return Err(Errno::EINVAL);
        }
        if old_fd == new_fd {
            return Err(Errno::EINVAL);
        }
        self.dup2_or_dup3(
            thread,
            files,
            old_fd,
            new_fd,
            (flags & O_CLOEXEC) != 0,
            true,
        )
    }

    fn dup2_or_dup3(
        &self,
        thread: &RegisteredThread,
        files: &FileDescriptionTable,
        old_fd: u32,
        new_fd: u32,
        cloexec: bool,
        reject_same: bool,
    ) -> Result<(u32, Option<Handle<FileDescription>>), Errno> {
        let _guard = self.lock.write();
        let mut meta = self.meta.lock().unwrap();
        if new_fd >= meta.nofile_limit {
            return Err(Errno::EBADF);
        }
        let old_slot = self.slots.get(old_fd).ok_or(Errno::EBADF)?;
        let file = old_slot.file.load(Ordering::Acquire);
        if !file.is_valid() {
            return Err(Errno::EBADF);
        }
        if old_fd == new_fd {
            if reject_same {
                return Err(Errno::EINVAL);
            }
            return Ok((new_fd, None));
        }

        {
            let pin = thread.pin();
            match files.try_pin_external_nonzero(&pin, file) {
                ExternalPin::Pinned => {}
                ExternalPin::Full => return Err(Errno::EMFILE),
                ExternalPin::Gone => return Err(Errno::EBADF),
            }
        }
        let new_slot = match self.slots.get_or_alloc(new_fd) {
            Ok(s) => s,
            Err(e) => {
                let pin = thread.pin();
                let _ = files.unpin_external(&pin, file);
                return Err(e.to_errno());
            }
        };
        let prev = new_slot.file.load(Ordering::Relaxed);
        new_slot
            .fd_flags
            .store(if cloexec { FD_CLOEXEC } else { 0 }, Ordering::Relaxed);
        new_slot.file.store(file, Ordering::Release);

        let replaced = if prev.is_valid() {
            Some(prev)
        } else {
            meta.open_count += 1;
            *meta
                .active_chunks
                .entry(new_fd >> FD_CHUNK_SHIFT)
                .or_insert(0) += 1;
            None
        };
        Ok((new_fd, replaced))
    }

    /// Remove `fd` from the table and return its [`Handle<FileDescription>`] so the
    /// caller can flush and unpin it **outside** `LockLevel::FdTable`.
    ///
    /// Automatically prunes empty sparse chunks from `active_chunks` in O(1).
    pub fn remove_fd(&self, fd: u32) -> Result<Handle<FileDescription>, Errno> {
        let _guard = self.lock.write();
        let mut meta = self.meta.lock().unwrap();
        let slot = self.slots.get(fd).ok_or(Errno::EBADF)?;
        let prev = slot.file.swap(Handle::INVALID, Ordering::AcqRel);
        if !prev.is_valid() {
            return Err(Errno::EBADF);
        }
        slot.fd_flags.store(0, Ordering::Relaxed);
        meta.open_count = meta.open_count.saturating_sub(1);
        if fd < meta.min_free_hint {
            meta.min_free_hint = fd;
        }
        let chunk_idx = fd >> FD_CHUNK_SHIFT;
        if let Some(count) = meta.active_chunks.get_mut(&chunk_idx) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                meta.active_chunks.remove(&chunk_idx);
            }
        }
        Ok(prev)
    }

    /// Close all descriptors marked `FD_CLOEXEC` (for `execve`), returning their
    /// `Handle<FileDescription>`s to be unpinned/released **outside** `LockLevel::FdTable`.
    pub fn take_close_on_exec(&self) -> Vec<Handle<FileDescription>> {
        let _guard = self.lock.write();
        let mut meta = self.meta.lock().unwrap();
        let FdTableMeta {
            ref mut open_count,
            ref mut min_free_hint,
            ref mut active_chunks,
            ..
        } = *meta;
        let mut closed = Vec::new();
        let mut empty_chunks = Vec::new();

        for (&chunk_idx, chunk_live) in active_chunks.iter_mut() {
            let base = chunk_idx << FD_CHUNK_SHIFT;
            let mut remaining = 0u16;
            for offset in 0..FD_CHUNK_LEN {
                let fd = base + offset;
                let Some(slot) = self.slots.get(fd) else {
                    break;
                };
                let h = slot.file.load(Ordering::Relaxed);
                if !h.is_valid() {
                    continue;
                }
                if (slot.fd_flags.load(Ordering::Relaxed) & FD_CLOEXEC) != 0 {
                    slot.file.store(Handle::INVALID, Ordering::Release);
                    slot.fd_flags.store(0, Ordering::Relaxed);
                    *open_count = open_count.saturating_sub(1);
                    if fd < *min_free_hint {
                        *min_free_hint = fd;
                    }
                    closed.push(h);
                } else {
                    remaining += 1;
                }
            }
            *chunk_live = remaining;
            if remaining == 0 {
                empty_chunks.push(chunk_idx);
            }
        }
        for c in empty_chunks {
            active_chunks.remove(&c);
        }
        closed
    }

    /// Close ALL descriptors in this table (used on process exit), returning their
    /// `Handle<FileDescription>`s to be unpinned/released **outside** `LockLevel::FdTable`.
    pub fn drain_all(&self) -> Vec<Handle<FileDescription>> {
        let _guard = self.lock.write();
        let mut meta = self.meta.lock().unwrap();
        let mut closed = Vec::with_capacity(meta.open_count);
        for &chunk_idx in meta.active_chunks.keys() {
            let base = chunk_idx << FD_CHUNK_SHIFT;
            for offset in 0..FD_CHUNK_LEN {
                let fd = base + offset;
                let Some(slot) = self.slots.get(fd) else {
                    break;
                };
                let h = slot.file.swap(Handle::INVALID, Ordering::AcqRel);
                if h.is_valid() {
                    slot.fd_flags.store(0, Ordering::Relaxed);
                    closed.push(h);
                }
            }
        }
        meta.active_chunks.clear();
        meta.open_count = 0;
        meta.min_free_hint = 0;
        closed
    }

    /// Clone this [`FdTable`] for `fork(2)` (without `CLONE_FILES`): copies all open
    /// descriptors and `FD_CLOEXEC` flags into a fresh table and pins every copied
    /// [`FileDescription`].
    pub fn clone_table(
        &self,
        thread: &RegisteredThread,
        files: &FileDescriptionTable,
    ) -> Result<Arc<Self>, Errno> {
        let _guard = self.lock.read();
        let src_meta = self.meta.lock().unwrap();
        let child = Self::new(src_meta.nofile_limit);
        let mut child_meta = child.meta.lock().unwrap();
        child_meta.min_free_hint = src_meta.min_free_hint;

        let mut pinned_so_far: Vec<Handle<FileDescription>> =
            Vec::with_capacity(src_meta.open_count);
        for &chunk_idx in src_meta.active_chunks.keys() {
            let base = chunk_idx << FD_CHUNK_SHIFT;
            let mut chunk_live_count = 0u16;
            for offset in 0..FD_CHUNK_LEN {
                let fd = base + offset;
                let Some(src_slot) = self.slots.get(fd) else {
                    break;
                };
                let h = src_slot.file.load(Ordering::Acquire);
                if !h.is_valid() {
                    continue;
                }
                let fd_flags = src_slot.fd_flags.load(Ordering::Acquire);
                let pinned = {
                    let pin = thread.pin();
                    files.try_pin_external_nonzero(&pin, h)
                };
                match pinned {
                    ExternalPin::Pinned => {}
                    ExternalPin::Gone => continue,
                    ExternalPin::Full => {
                        let pin = thread.pin();
                        for prev in pinned_so_far {
                            let _ = files.unpin_external(&pin, prev);
                        }
                        return Err(Errno::EMFILE);
                    }
                }
                let dst_slot = match child.slots.get_or_alloc(fd) {
                    Ok(s) => s,
                    Err(e) => {
                        let pin = thread.pin();
                        let _ = files.unpin_external(&pin, h);
                        for prev in pinned_so_far {
                            let _ = files.unpin_external(&pin, prev);
                        }
                        return Err(e.to_errno());
                    }
                };
                dst_slot.fd_flags.store(fd_flags, Ordering::Relaxed);
                dst_slot.file.store(h, Ordering::Release);
                pinned_so_far.push(h);
                child_meta.open_count += 1;
                chunk_live_count += 1;
            }
            if chunk_live_count > 0 {
                child_meta.active_chunks.insert(chunk_idx, chunk_live_count);
            }
        }
        drop(child_meta);
        Ok(child)
    }

    fn find_free_fd_locked(&self, start: u32, limit: u32) -> Result<u32, Errno> {
        let mut fd = start;
        while fd < limit {
            match self.slots.get(fd) {
                None => return Ok(fd),
                Some(slot) => {
                    if !slot.file.load(Ordering::Relaxed).is_valid() {
                        return Ok(fd);
                    }
                }
            }
            fd += 1;
        }
        Err(Errno::EMFILE)
    }
}
