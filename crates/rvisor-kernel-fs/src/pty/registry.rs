//! Dynamic `devpts` filesystem ([`DevPtsFs`]) and Unix98 PTY registry ([`PtyRegistry`]).

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, RwLock, Weak};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{SIGCONT, SIGHUP};
use rvisor_kernel_core::HostError;
use rvisor_kernel_table::{DeferredList, QuiescenceDomain, RegisteredThread};
use rvisor_kernel_task::TaskTables;

use crate::abi::{PollEvents, S_ALLPERMS, makedev};
use crate::epoll::EpollRegistry;
use crate::fs::{CreateInodeSpec, Filesystem, FilesystemConfig};
use crate::ops::FileKind;

use super::pair::{CapturedPtyState, Pty, deliver_signals_unlocked, kernel_siginfo};
use super::termios::{PtySignalEvent, PtySignalSink, UNIX98_PTY_SLAVE_MAJOR};

/// Dynamic `/dev/pts` filesystem exposing active PTY slaves (`/dev/pts/<n>`).
pub struct DevPtsFs {
    fs: Arc<Filesystem>,
}

impl DevPtsFs {
    /// Create a new `devpts` filesystem and register it with `pty_registry` so opening
    /// `/dev/ptmx` automatically publishes `/dev/pts/<n>` here and closing the master
    /// removes it.
    pub fn new(
        quiescence: Arc<QuiescenceDomain>,
        thread: &RegisteredThread,
        pty_registry: &PtyRegistry,
    ) -> Result<Self, Errno> {
        let config = FilesystemConfig::compact("devpts");
        let fs = Filesystem::new(quiescence, thread, config, None).map_err(HostError::to_errno)?;
        pty_registry.attach_devpts(thread, &fs)?;
        Ok(Self { fs })
    }

    #[inline]
    pub fn filesystem(&self) -> Arc<Filesystem> {
        Arc::clone(&self.fs)
    }
}

struct PtyAllocator {
    next_id: u64,
    used_indices: BTreeSet<u32>,
}

/// Sandbox-wide Unix98 PTY registry managing `/dev/ptmx`, `/dev/pts/<n>`, master/slave
/// file operations, and signal sinks.
pub struct PtyRegistry {
    alloc: Mutex<PtyAllocator>,
    pub(super) ptys: RwLock<HashMap<u64, Arc<Pty>>>,
    devpts_mounts: Mutex<Vec<Weak<Filesystem>>>,
    signal_sink: RwLock<Option<Arc<dyn PtySignalSink>>>,
    default_locked: Mutex<bool>,
    pub(super) tasks: Arc<TaskTables>,
    pub(super) epoll: Arc<EpollRegistry>,
}

impl PtyRegistry {
    pub fn new(tasks: Arc<TaskTables>, epoll: Arc<EpollRegistry>) -> Arc<Self> {
        Arc::new(Self {
            alloc: Mutex::new(PtyAllocator {
                next_id: 1,
                used_indices: BTreeSet::new(),
            }),
            ptys: RwLock::new(HashMap::new()),
            devpts_mounts: Mutex::new(Vec::new()),
            signal_sink: RwLock::new(None),
            default_locked: Mutex::new(true),
            tasks,
            epoll,
        })
    }

    /// Configure whether newly opened `/dev/ptmx` PTYs start locked (default `true`,
    /// requiring `TIOCSPTLCK(0)` before opening `/dev/pts/<n>`, matching Linux).
    pub fn set_default_locked(&self, locked: bool) {
        *self.default_locked.lock().unwrap() = locked;
    }

    /// Install (or clear) a signal callback invoked outside all kernel locks whenever
    /// a PTY emits `SIGINT`/`SIGQUIT`/`SIGTSTP`/`SIGWINCH`/`SIGHUP`.
    pub fn set_signal_sink(&self, sink: Option<Arc<dyn PtySignalSink>>) {
        *self.signal_sink.write().unwrap() = sink;
    }

    pub(super) fn current_sink(&self) -> Option<Arc<dyn PtySignalSink>> {
        self.signal_sink.read().unwrap().clone()
    }

    /// Look up a live PTY by its `pty_id` (`backend_id`).
    #[inline]
    pub fn get(&self, pty_id: u64) -> Option<Arc<Pty>> {
        self.ptys.read().unwrap().get(&pty_id).cloned()
    }

    /// Number of currently live PTY pairs (for diagnostics / leak tests).
    #[inline]
    pub fn active_count(&self) -> usize {
        self.ptys.read().unwrap().len()
    }

    /// Attach a `devpts` [`Filesystem`] so active and future PTY slaves are exposed as `/<n>`.
    pub fn attach_devpts(
        &self,
        thread: &RegisteredThread,
        fs: &Arc<Filesystem>,
    ) -> Result<(), Errno> {
        let existing: Vec<(u32, u64, u32, u32, u32)> = {
            let ptys = self.ptys.read().unwrap();
            ptys.values()
                .filter_map(|p| {
                    let _g = p.lock.read();
                    let inner = p.inner.lock().unwrap();
                    if inner.master_open && !inner.pts_unpublished {
                        Some((p.index, p.id, inner.pts_mode, inner.pts_uid, inner.pts_gid))
                    } else {
                        None
                    }
                })
                .collect()
        };

        {
            let mut mounts = self.devpts_mounts.lock().unwrap();
            mounts.retain(|w| w.strong_count() > 0);
            mounts.push(Arc::downgrade(fs));
        }

        for (idx, pty_id, mode, uid, gid) in existing {
            let _ = publish_pts_node(thread, fs, idx, pty_id, mode, uid, gid);
        }
        Ok(())
    }

    /// Update cached `/dev/pts/<n>` mode and owner on `PtyInner` so `fstat` and
    /// snapshot capture stay current even after `/dev/pts/<n>` is unpublished.
    pub(crate) fn set_pts_metadata(&self, pty_id: u64, mode_perms: u32, uid: u32, gid: u32) {
        if let Some(pty) = self.get(pty_id) {
            let _g = pty.lock.write();
            let mut inner = pty.inner.lock().unwrap();
            inner.pts_mode = mode_perms & S_ALLPERMS;
            inner.pts_uid = uid;
            inner.pts_gid = gid;
        }
    }

    /// Return `(pty_index, master_open)` for `pty_id` if it is currently live.
    pub fn pty_console_state(&self, pty_id: u64) -> Option<(u32, bool)> {
        let pty = self.get(pty_id)?;
        let _g = pty.lock.read();
        let inner = pty.inner.lock().unwrap();
        Some((pty.index, inner.master_open))
    }

    /// Snapshot `next_id` and every live PTY in deterministic `id` order.
    pub(crate) fn snapshot_all(&self, thread: &RegisteredThread) -> (u64, Vec<CapturedPtyState>) {
        let next_id = self.alloc.lock().unwrap().next_id;
        let mut live: Vec<Arc<Pty>> = self.ptys.read().unwrap().values().cloned().collect();
        live.sort_by_key(|p| p.id);
        let devpts_mounts = self.live_devpts_mounts();

        let mut out = Vec::with_capacity(live.len());
        for pty in live {
            let mut state = {
                let _g = pty.lock.read();
                let inner = pty.inner.lock().unwrap();
                CapturedPtyState {
                    id: pty.id,
                    index: pty.index,
                    locked: inner.locked,
                    master_open: inner.master_open,
                    hung_up: inner.hung_up,
                    pts_unpublished: inner.pts_unpublished,
                    slave_open_count: inner.slave_open_count,
                    slave_ever_opened: inner.slave_ever_opened,
                    session: inner.session,
                    fg_pgrp: inner.ldisc.fg_pgrp(),
                    packet_mode: inner.packet_mode,
                    pkt_status: inner.pkt_status,
                    pts_mode: inner.pts_mode,
                    pts_uid: inner.pts_uid,
                    pts_gid: inner.pts_gid,
                    termios: inner.ldisc.termios(),
                    winsize: inner.ldisc.winsize(),
                    out_col: inner.ldisc.out_col,
                    canon_line: inner.ldisc.canon_line.clone(),
                    slave_ready: inner.ldisc.capture_slave_ready(),
                    master_read_buf: inner.ldisc.master_read_buf.iter().copied().collect(),
                    pending_signals: inner.pending_signals.iter().copied().collect(),
                }
            };
            // Read live chmod/chown metadata from `/dev/pts/<index>` outside `pty.lock`.
            let name = state.index.to_string();
            for fs in &devpts_mounts {
                if let Ok(dentry) =
                    fs.lookup_child_pinned(thread, fs.root_dentry(), name.as_bytes())
                {
                    let inode = {
                        let pin = thread.pin();
                        fs.dentry_cold
                            .get(&pin, &fs.dentries, dentry)
                            .map(|c| c.inode.load(Ordering::Acquire))
                    };
                    if let Some(inode) = inode
                        && let Ok(st) = fs.stat_inode(inode)
                    {
                        state.pts_mode = st.mode & S_ALLPERMS;
                        state.pts_uid = st.uid;
                        state.pts_gid = st.gid;
                    }
                    fs.unpin_dentry(thread, dentry);
                    break;
                }
            }
            out.push(state);
        }
        (next_id, out)
    }

    /// Ensure future PTY allocations pick an id `>= min_next_id`.
    pub(crate) fn advance_next_id(&self, min_next_id: u64) {
        let mut alloc = self.alloc.lock().unwrap();
        if alloc.next_id < min_next_id {
            alloc.next_id = min_next_id;
        }
    }

    /// Restore a live PTY with its exact `id` and `/dev/pts/<index>` number (`slave_open_count`
    /// starts at `0` and is incremented by [`Self::attach_restored_slave`] for each slave OFD).
    pub(crate) fn restore_pty(
        &self,
        thread: &RegisteredThread,
        state: CapturedPtyState,
    ) -> Result<(), Errno> {
        let master_wq = self
            .tasks
            .wait_table()
            .create_queue(thread)
            .map_err(HostError::to_errno)?;
        let slave_wq = match self.tasks.wait_table().create_queue(thread) {
            Ok(q) => q,
            Err(e) => {
                self.tasks.wait_table().destroy_queue(master_wq, thread);
                return Err(e.to_errno());
            }
        };

        let id = state.id;
        let index = state.index;
        let publish = state.master_open && !state.pts_unpublished;
        let pts_mode = state.pts_mode & S_ALLPERMS;
        let pts_uid = state.pts_uid;
        let pts_gid = state.pts_gid;

        {
            let mut alloc = self.alloc.lock().unwrap();
            let mut ptys = self.ptys.write().unwrap();
            let Some(next_id) = (id != 0).then(|| id.checked_add(1)).flatten() else {
                drop(ptys);
                drop(alloc);
                self.tasks.wait_table().destroy_queue(master_wq, thread);
                self.tasks.wait_table().destroy_queue(slave_wq, thread);
                return Err(Errno::ENOSPC);
            };
            if ptys.contains_key(&id) || alloc.used_indices.contains(&index) {
                drop(ptys);
                drop(alloc);
                self.tasks.wait_table().destroy_queue(master_wq, thread);
                self.tasks.wait_table().destroy_queue(slave_wq, thread);
                return Err(Errno::EEXIST);
            }
            alloc.used_indices.insert(index);
            if alloc.next_id < next_id {
                alloc.next_id = next_id;
            }
            ptys.insert(id, Arc::new(Pty::from_snapshot(state, master_wq, slave_wq)));
        }

        if publish {
            let mounts = self.live_devpts_mounts();
            for fs in mounts {
                let _ = publish_pts_node(thread, &fs, index, id, pts_mode, pts_uid, pts_gid);
            }
        }
        Ok(())
    }

    /// Increment `slave_open_count` for a restored slave OFD without checking `locked`/`master_open`.
    pub(crate) fn attach_restored_slave(&self, pty_id: u64) -> Result<(), Errno> {
        let pty = self.get(pty_id).ok_or(Errno::EIO)?;
        let _g = pty.lock.write();
        let mut inner = pty.inner.lock().unwrap();
        inner.slave_open_count = inner.slave_open_count.checked_add(1).ok_or(Errno::EMFILE)?;
        Ok(())
    }

    /// Undo [`Self::attach_restored_slave`] if allocating the `FileDescription` failed.
    pub(crate) fn detach_restored_slave(&self, pty_id: u64) {
        if let Some(pty) = self.get(pty_id) {
            let _g = pty.lock.write();
            let mut inner = pty.inner.lock().unwrap();
            inner.slave_open_count = inner.slave_open_count.saturating_sub(1);
        }
    }

    /// Roll back a restored PTY on mid-restore failure, releasing its index, devpts node, and queues.
    pub(crate) fn rollback_pty(&self, pty_id: u64, thread: &RegisteredThread) {
        let removed = self.ptys.write().unwrap().remove(&pty_id);
        if let Some(pty) = removed {
            let mounts = self.live_devpts_mounts();
            for fs in mounts {
                unpublish_pts_node(thread, &fs, pty.index);
            }
            self.alloc.lock().unwrap().used_indices.remove(&pty.index);
            self.tasks.wait_table().destroy_queue(pty.master_wq, thread);
            self.tasks.wait_table().destroy_queue(pty.slave_wq, thread);
        }
    }

    /// Allocate a new PTY master (invoked when opening `/dev/ptmx`), publishing `/dev/pts/<n>`
    /// across all attached `devpts` mounts. Returns `(pty_id, pty_index)`.
    pub fn open_ptmx(&self, thread: &RegisteredThread) -> Result<(u64, u32), Errno> {
        let master_wq = self
            .tasks
            .wait_table()
            .create_queue(thread)
            .map_err(HostError::to_errno)?;
        let slave_wq = match self.tasks.wait_table().create_queue(thread) {
            Ok(q) => q,
            Err(e) => {
                self.tasks.wait_table().destroy_queue(master_wq, thread);
                return Err(e.to_errno());
            }
        };

        let locked = *self.default_locked.lock().unwrap();
        let (id, index) = {
            let mut alloc = self.alloc.lock().unwrap();
            let Some(next_id) = alloc.next_id.checked_add(1) else {
                drop(alloc);
                self.tasks.wait_table().destroy_queue(master_wq, thread);
                self.tasks.wait_table().destroy_queue(slave_wq, thread);
                return Err(Errno::ENOSPC);
            };
            let mut idx = 0u32;
            while alloc.used_indices.contains(&idx) {
                let Some(next_idx) = idx.checked_add(1) else {
                    drop(alloc);
                    self.tasks.wait_table().destroy_queue(master_wq, thread);
                    self.tasks.wait_table().destroy_queue(slave_wq, thread);
                    return Err(Errno::ENOSPC);
                };
                idx = next_idx;
            }
            let id = alloc.next_id;
            alloc.next_id = next_id;
            alloc.used_indices.insert(idx);
            (id, idx)
        };

        let pty = Arc::new(Pty::new(id, index, locked, master_wq, slave_wq));
        self.ptys.write().unwrap().insert(id, pty);

        let mounts = self.live_devpts_mounts();
        for fs in mounts {
            let _ = publish_pts_node(thread, &fs, index, id, 0o620, 0, 0);
        }

        Ok((id, index))
    }

    /// Open a slave handle for `pty_id` (invoked when opening `/dev/pts/<n>` or `/dev/tty`).
    ///
    /// Rejects locked PTYs (`TIOCSPTLCK`) and closed masters with `EIO`.
    pub fn open_slave(&self, pty_id: u64, allow_locked: bool) -> Result<u32, Errno> {
        let pty = self.get(pty_id).ok_or(Errno::EIO)?;
        let _guard = pty.lock.write();
        let mut inner = pty.inner.lock().unwrap();
        if !inner.master_open {
            return Err(Errno::EIO);
        }
        if inner.locked && !allow_locked {
            return Err(Errno::EIO);
        }
        inner.slave_open_count += 1;
        inner.slave_ever_opened = true;
        Ok(pty.index)
    }

    /// Release the master end of `pty_id`.
    pub fn release_master(&self, pty_id: u64, thread: &RegisteredThread) {
        let Some(pty) = self.get(pty_id) else {
            return;
        };
        let mut deferred = DeferredList::new();
        let (hup_signal, session) = {
            let _guard = pty.lock.write();
            let mut inner = pty.inner.lock().unwrap();
            inner.master_open = false;
            let session = std::mem::take(&mut inner.session);
            let _ = self.tasks.wait_table().notify(
                pty.slave_wq,
                (PollEvents::HUP | PollEvents::IN | PollEvents::ERR)
                    .with_norm_aliases()
                    .bits(),
                thread,
                &mut deferred,
            );
            let _ = self.tasks.wait_table().notify(
                pty.master_wq,
                PollEvents::HUP.bits(),
                thread,
                &mut deferred,
            );
            let fg = inner.ldisc.fg_pgrp();
            let hup = if fg > 0 {
                let ev = PtySignalEvent {
                    pty_index: pty.index,
                    pgrp: fg,
                    signo: SIGHUP,
                };
                Pty::record_signals(&mut inner, &[ev]);
                Some(ev)
            } else {
                None
            };
            (hup, session)
        };

        // Strictly outside `PipeOrSocket (120)`!
        if !deferred.is_empty() {
            self.epoll.drain_deferred(thread, &mut deferred);
        }
        let sink = self.current_sink();
        let fg_pgrp = hup_signal.map_or(0, |ev| ev.pgrp);
        if let Some(ev) = hup_signal {
            deliver_signals_unlocked(&self.tasks, thread, sink.as_ref(), &[ev]);
            if session != 0 {
                let cont = PtySignalEvent {
                    pty_index: pty.index,
                    pgrp: ev.pgrp,
                    signo: SIGCONT,
                };
                deliver_signals_unlocked(&self.tasks, thread, sink.as_ref(), &[cont]);
            }
        }
        // Linux hangup: SIGHUP then SIGCONT to the session leader if distinct from fg_pgrp.
        if session != 0 && session as i32 != fg_pgrp {
            for signo in [SIGHUP, SIGCONT] {
                let _ = self
                    .tasks
                    .kill_process(session, signo, kernel_siginfo(), thread);
                if let Some(s) = &sink {
                    s.on_signal(PtySignalEvent {
                        pty_index: pty.index,
                        pgrp: session as i32,
                        signo,
                    });
                }
            }
        }

        // Remove `/dev/pts/<n>` from all mounted `devpts` filesystems BEFORE marking
        // `pts_unpublished = true` so `used_indices` can NEVER recycle `pty.index`
        // while this old unlink is still pending (prevents ABA unlink of a new PTY).
        let mounts = self.live_devpts_mounts();
        for fs in mounts {
            unpublish_pts_node(thread, &fs, pty.index);
        }

        let destroy_now = {
            let _guard = pty.lock.write();
            let mut inner = pty.inner.lock().unwrap();
            inner.pts_unpublished = true;
            inner.slave_open_count == 0
        };

        if destroy_now {
            self.destroy_pty(pty_id, pty.index, thread);
        }
    }

    /// Release one slave open file description of `pty_id`.
    pub fn release_slave(&self, pty_id: u64, thread: &RegisteredThread) {
        let Some(pty) = self.get(pty_id) else {
            return;
        };
        let mut deferred = DeferredList::new();
        let (destroy_now, last) = {
            let _guard = pty.lock.write();
            let mut inner = pty.inner.lock().unwrap();
            inner.slave_open_count = inner.slave_open_count.saturating_sub(1);
            let last = inner.slave_open_count == 0;
            if last {
                let _ = self.tasks.wait_table().notify(
                    pty.master_wq,
                    (PollEvents::HUP | PollEvents::IN)
                        .with_norm_aliases()
                        .bits(),
                    thread,
                    &mut deferred,
                );
            }
            (!inner.master_open && last && inner.pts_unpublished, last)
        };

        if !deferred.is_empty() {
            self.epoll.drain_deferred(thread, &mut deferred);
        }
        if last {
            pty.master_ready(PollEvents::HUP | PollEvents::IN);
        }
        if destroy_now {
            self.destroy_pty(pty_id, pty.index, thread);
        }
    }

    fn destroy_pty(&self, pty_id: u64, index: u32, thread: &RegisteredThread) {
        let Some(pty) = self.ptys.write().unwrap().remove(&pty_id) else {
            return;
        };
        self.tasks.wait_table().destroy_queue(pty.master_wq, thread);
        self.tasks.wait_table().destroy_queue(pty.slave_wq, thread);
        self.alloc.lock().unwrap().used_indices.remove(&index);
    }

    fn live_devpts_mounts(&self) -> Vec<Arc<Filesystem>> {
        let mut mounts = self.devpts_mounts.lock().unwrap();
        let mut live = Vec::new();
        mounts.retain(|w| {
            if let Some(fs) = w.upgrade() {
                live.push(fs);
                true
            } else {
                false
            }
        });
        live
    }
}

fn publish_pts_node(
    thread: &RegisteredThread,
    fs: &Filesystem,
    index: u32,
    pty_id: u64,
    mode_perms: u32,
    uid: u32,
    gid: u32,
) -> Result<(), Errno> {
    let name = index.to_string();
    let mut spec = CreateInodeSpec::char_dev(
        mode_perms,
        makedev(UNIX98_PTY_SLAVE_MAJOR, index),
        FileKind::PTY_SLAVE,
        pty_id,
    );
    spec.uid = uid;
    spec.gid = gid;
    let _ = fs.create_entry(thread, fs.root_dentry(), name.as_bytes(), &spec, false)?;
    Ok(())
}

fn unpublish_pts_node(thread: &RegisteredThread, fs: &Filesystem, index: u32) {
    let name = index.to_string();
    let _ = fs.unlink(thread, fs.root_dentry(), name.as_bytes());
}
