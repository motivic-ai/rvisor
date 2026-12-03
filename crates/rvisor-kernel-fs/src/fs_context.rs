//! Process filesystem context (`Table<FsContext>`: `root`, `cwd`, `umask`),
//! shareable across threads via `CLONE_FS` and cloneable on `fork`.

use core::sync::atomic::{AtomicU32, Ordering};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::{Dentry, FsContext, Inode, Mount};
use rvisor_kernel_core::{HostError, LockLevel};
use rvisor_kernel_table::{
    AtomicColumn, CachePadded, GuardedColumn, Handle, LockColumn, RegisteredThread, Table,
    TableConfig, TableSet, TableStats, define_plain,
};

use crate::mount::{MountTable, PathHandle, PinnedPath};
use crate::name::host_to_errno;

const FSCTX_PIN_MASK: u32 = 0x7FFF_FFFF;
const FSCTX_DEAD_BIT: u32 = 1 << 31;

define_plain! {
    /// Guarded per-context filesystem state (`root`, `cwd`, `ctty_pty_id`, `umask`).
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    pub struct FsContextState {
        pub root_mount: Handle<Mount>,
        pub root_dentry: Handle<Dentry>,
        pub root_inode: Handle<Inode>,
        pub cwd_mount: Handle<Mount>,
        pub cwd_dentry: Handle<Dentry>,
        pub cwd_inode: Handle<Inode>,
        /// Optional controlling TTY PTY ID (`0` = no controlling terminal).
        pub ctty_pty_id: u64,
        pub umask: u32,
        pub _pad: u32,
    }
}

const _: () = {
    assert!(core::mem::size_of::<FsContextState>() == 64);
};

impl FsContextState {
    #[inline]
    pub const fn root(&self) -> PathHandle {
        PathHandle {
            mount: self.root_mount,
            dentry: self.root_dentry,
            inode: self.root_inode,
        }
    }

    #[inline]
    pub const fn cwd(&self) -> PathHandle {
        PathHandle {
            mount: self.cwd_mount,
            dentry: self.cwd_dentry,
            inode: self.cwd_inode,
        }
    }
}

/// Core table of task filesystem contexts (`Table<FsContext>`).
pub struct FsContextTable {
    table: Table<FsContext>,
    pin: AtomicColumn<FsContext, CachePadded<AtomicU32>>,
    lock: LockColumn<FsContext>,
    state: GuardedColumn<FsContext, FsContextState>,
}

impl FsContextTable {
    pub fn new(table_set: &TableSet) -> Result<Self, HostError> {
        let table = table_set.create_table::<FsContext>(TableConfig::small());
        let pin = table.add_atomic_column::<CachePadded<AtomicU32>>()?;
        let lock = table.add_lock_column(LockLevel::FdTable)?;
        let state = table.add_guarded_column::<FsContextState>(lock.domain())?;
        Ok(Self {
            table,
            pin,
            lock,
            state,
        })
    }

    /// Create a new [`FsContext`] taking ownership of the pins in `root` and `cwd`.
    pub fn create(
        &self,
        thread: &RegisteredThread,
        mounts: &MountTable,
        root: PinnedPath,
        cwd: PinnedPath,
        umask: u32,
    ) -> Result<Handle<FsContext>, Errno> {
        let mut draft = match self.table.alloc_draft(thread) {
            Ok(d) => d,
            Err(e) => {
                mounts.unpin_path(thread, root);
                mounts.unpin_path(thread, cwd);
                return Err(host_to_errno(e));
            }
        };
        self.pin.init(&draft, |p| p.store(1, Ordering::Relaxed));
        self.state.init(
            &mut draft,
            FsContextState {
                root_mount: root.mount,
                root_dentry: root.dentry,
                root_inode: root.inode,
                cwd_mount: cwd.mount,
                cwd_dentry: cwd.dentry,
                cwd_inode: cwd.inode,
                ctty_pty_id: 0,
                umask: umask & 0o777,
                _pad: 0,
            },
        );
        Ok(draft.publish())
    }

    /// Share an existing [`FsContext`] (`CLONE_FS`: increments pin count).
    pub fn share(
        &self,
        thread: &RegisteredThread,
        ctx: Handle<FsContext>,
    ) -> Result<Handle<FsContext>, Errno> {
        let pin = thread.pin();
        let word = self.pin.get(&pin, &self.table, ctx).ok_or(Errno::ENOENT)?;
        let mut cur = word.load(Ordering::Acquire);
        loop {
            if (cur & FSCTX_DEAD_BIT) != 0 {
                return Err(Errno::ENOENT);
            }
            let count = cur & FSCTX_PIN_MASK;
            assert!(count < FSCTX_PIN_MASK, "FsContext pin overflow");
            match word.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return Ok(ctx),
                Err(actual) => cur = actual,
            }
        }
    }

    /// Clone an [`FsContext`] for `fork(2)` (without `CLONE_FS`): allocates a fresh
    /// row with its own pins on `root` and `cwd` and identical `umask` and controlling TTY.
    pub fn clone_context(
        &self,
        thread: &RegisteredThread,
        mounts: &MountTable,
        src: Handle<FsContext>,
    ) -> Result<Handle<FsContext>, Errno> {
        let (root, cwd, umask, ctty) = self.pin_root_cwd_and_meta(thread, mounts, src)?;
        let ctx = self.create(thread, mounts, root, cwd, umask)?;
        if ctty != 0 {
            let _ = self.set_controlling_tty(ctx, Some(ctty));
        }
        Ok(ctx)
    }

    /// Read a copy of `(root, cwd, umask)` under shared row lock (dropped before return).
    pub fn snapshot(&self, ctx: Handle<FsContext>) -> Result<FsContextState, Errno> {
        let guard = self.lock.read(&self.table, ctx).ok_or(Errno::ENOENT)?;
        Ok(*guard.read(&self.state))
    }

    /// Return pinned `(root, cwd)` handles while holding the shared row lock so a
    /// concurrent `chdir`/`chroot` from a `CLONE_FS` sibling cannot unpin the paths
    /// before they are pinned.
    pub fn pin_root_and_cwd(
        &self,
        thread: &RegisteredThread,
        mounts: &MountTable,
        ctx: Handle<FsContext>,
    ) -> Result<(PinnedPath, PinnedPath), Errno> {
        let (root, cwd, _, _) = self.pin_root_cwd_and_meta(thread, mounts, ctx)?;
        Ok((root, cwd))
    }

    fn pin_root_cwd_and_meta(
        &self,
        thread: &RegisteredThread,
        mounts: &MountTable,
        ctx: Handle<FsContext>,
    ) -> Result<(PinnedPath, PinnedPath, u32, u64), Errno> {
        let guard = self.lock.read(&self.table, ctx).ok_or(Errno::ENOENT)?;
        let snap = *guard.read(&self.state);
        let root = mounts.pin_path(thread, snap.root()).ok_or(Errno::ENOENT)?;
        let cwd = match mounts.pin_path(thread, snap.cwd()) {
            Some(c) => c,
            None => {
                drop(guard);
                mounts.unpin_path(thread, root);
                return Err(Errno::ENOENT);
            }
        };
        Ok((root, cwd, snap.umask, snap.ctty_pty_id))
    }

    /// Update `cwd` (`chdir`), transferring `new_cwd`'s pins into `ctx` and unpinning
    /// the previous `cwd` strictly outside `FsContext`'s lock.
    pub fn set_cwd(
        &self,
        thread: &RegisteredThread,
        mounts: &MountTable,
        ctx: Handle<FsContext>,
        new_cwd: PinnedPath,
    ) -> Result<(), Errno> {
        let old_cwd = {
            let Some(mut guard) = self.lock.write(&self.table, ctx) else {
                mounts.unpin_path(thread, new_cwd);
                return Err(Errno::ENOENT);
            };
            let st = guard.write(&self.state);
            let prev = PinnedPath {
                mount: st.cwd_mount,
                dentry: st.cwd_dentry,
                inode: st.cwd_inode,
            };
            st.cwd_mount = new_cwd.mount;
            st.cwd_dentry = new_cwd.dentry;
            st.cwd_inode = new_cwd.inode;
            prev
        };
        mounts.unpin_path(thread, old_cwd);
        Ok(())
    }

    /// Update `root` (`chroot`), transferring `new_root`'s pins into `ctx` and unpinning
    /// the previous `root` strictly outside `FsContext`'s lock.
    pub fn set_root(
        &self,
        thread: &RegisteredThread,
        mounts: &MountTable,
        ctx: Handle<FsContext>,
        new_root: PinnedPath,
    ) -> Result<(), Errno> {
        let old_root = {
            let Some(mut guard) = self.lock.write(&self.table, ctx) else {
                mounts.unpin_path(thread, new_root);
                return Err(Errno::ENOENT);
            };
            let st = guard.write(&self.state);
            let prev = PinnedPath {
                mount: st.root_mount,
                dentry: st.root_dentry,
                inode: st.root_inode,
            };
            st.root_mount = new_root.mount;
            st.root_dentry = new_root.dentry;
            st.root_inode = new_root.inode;
            prev
        };
        mounts.unpin_path(thread, old_root);
        Ok(())
    }

    /// Atomically replace `umask` (masked to `0o777`) and return the previous `umask`.
    pub fn set_umask(&self, ctx: Handle<FsContext>, new_mask: u32) -> Result<u32, Errno> {
        let mut guard = self.lock.write(&self.table, ctx).ok_or(Errno::ENOENT)?;
        let st = guard.write(&self.state);
        let prev = st.umask;
        st.umask = new_mask & 0o777;
        Ok(prev)
    }

    /// Read current `umask`.
    pub fn umask(&self, ctx: Handle<FsContext>) -> Result<u32, Errno> {
        Ok(self.snapshot(ctx)?.umask)
    }

    /// Attach or detach the controlling terminal PTY ID for `ctx` (used by `/dev/tty`).
    pub fn set_controlling_tty(
        &self,
        ctx: Handle<FsContext>,
        pty_id: Option<u64>,
    ) -> Result<(), Errno> {
        let mut guard = self.lock.write(&self.table, ctx).ok_or(Errno::ENOENT)?;
        guard.write(&self.state).ctty_pty_id = pty_id.unwrap_or(0);
        Ok(())
    }

    /// Return the controlling terminal PTY ID attached to `ctx`, if any.
    pub fn controlling_tty(&self, ctx: Handle<FsContext>) -> Result<Option<u64>, Errno> {
        let id = self.snapshot(ctx)?.ctty_pty_id;
        Ok((id != 0).then_some(id))
    }

    /// Release one reference on `ctx`. When the last holder exits, unpins `root` and
    /// `cwd` and frees the `FsContext` row outside all locks.
    pub fn unpin(&self, thread: &RegisteredThread, mounts: &MountTable, ctx: Handle<FsContext>) {
        let killed = {
            let pin = thread.pin();
            let Some(word) = self.pin.get(&pin, &self.table, ctx) else {
                return;
            };
            let mut cur = word.load(Ordering::Acquire);
            loop {
                let count = cur & FSCTX_PIN_MASK;
                if count == 0 {
                    return;
                }
                let next = if count == 1 { FSCTX_DEAD_BIT } else { cur - 1 };
                match word.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire) {
                    Ok(_) => break count == 1,
                    Err(actual) => cur = actual,
                }
            }
        };

        if killed {
            let paths = self.snapshot(ctx).ok();
            let _ = self.table.free(thread, ctx);
            if let Some(st) = paths {
                mounts.unpin_path(
                    thread,
                    PinnedPath {
                        mount: st.root_mount,
                        dentry: st.root_dentry,
                        inode: st.root_inode,
                    },
                );
                mounts.unpin_path(
                    thread,
                    PinnedPath {
                        mount: st.cwd_mount,
                        dentry: st.cwd_dentry,
                        inode: st.cwd_inode,
                    },
                );
            }
        }
    }

    /// Snapshot statistics for diagnostics and leak checks.
    pub fn stats(&self) -> TableStats {
        self.table.stats()
    }
}
