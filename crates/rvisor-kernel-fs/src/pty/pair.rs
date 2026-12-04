//! Per-PTY master/slave pair ([`Pty`]), snapshot state, and unlocked signal delivery.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, RwLock};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{SI_KERNEL, SigInfo};
use rvisor_kernel_core::LockLevel;
use rvisor_kernel_core::kind::WaitQueue;
use rvisor_kernel_table::{DeferredList, GlobalLock, Handle, RegisteredThread, held_lock_count};
use rvisor_kernel_task::TaskTables;

use crate::abi::{PollEvents, S_ALLPERMS};
use crate::epoll::EpollRegistry;
use crate::ops::ReadinessListener;

use super::ldisc::{CapturedSlaveRecord, LineDiscipline};
use super::termios::{
    MAX_PENDING_SIGNAL_EVENTS, PTY_BUF_CAPACITY, PtySignalEvent, PtySignalSink, TOSTOP, Termios,
    Winsize,
};

pub(super) struct PtyInner {
    pub(super) ldisc: LineDiscipline,
    pub(super) locked: bool,
    pub(super) master_open: bool,
    pub(super) hung_up: bool,
    pub(super) pts_unpublished: bool,
    pub(super) slave_open_count: u32,
    pub(super) slave_ever_opened: bool,
    /// Session this PTY is the controlling terminal of (`0`: none).
    pub(super) session: u32,
    /// Packet mode enabled on master via `TIOCPKT`.
    pub(super) packet_mode: bool,
    /// Pending packet-mode control status bits (`TIOCPKT_FLUSHREAD | TIOCPKT_FLUSHWRITE`).
    pub(super) pkt_status: u8,
    pub(super) pending_signals: VecDeque<PtySignalEvent>,
    /// Preserved `/dev/pts/<n>` inode permissions and ownership.
    pub(super) pts_mode: u32,
    pub(super) pts_uid: u32,
    pub(super) pts_gid: u32,
}

/// Captured/restored kernel state of a single live PTY.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CapturedPtyState {
    pub id: u64,
    pub index: u32,
    pub locked: bool,
    pub master_open: bool,
    pub hung_up: bool,
    pub pts_unpublished: bool,
    pub slave_open_count: u32,
    pub slave_ever_opened: bool,
    pub session: u32,
    pub fg_pgrp: i32,
    pub packet_mode: bool,
    pub pkt_status: u8,
    pub pts_mode: u32,
    pub pts_uid: u32,
    pub pts_gid: u32,
    pub termios: Termios,
    pub winsize: Winsize,
    pub out_col: usize,
    pub canon_line: Vec<u8>,
    pub slave_ready: Vec<CapturedSlaveRecord>,
    pub master_read_buf: Vec<u8>,
    pub pending_signals: Vec<PtySignalEvent>,
}

/// A single Unix98 master/slave PTY pair protected at `LockLevel::PipeOrSocket` (120).
pub struct Pty {
    pub(super) id: u64,
    pub(super) index: u32,
    pub(super) lock: GlobalLock,
    pub(super) inner: Mutex<PtyInner>,
    pub(super) master_wq: Handle<WaitQueue>,
    pub(super) slave_wq: Handle<WaitQueue>,
    pub(super) master_listener: RwLock<Option<Arc<dyn ReadinessListener>>>,
}

impl Pty {
    pub(super) fn new(
        id: u64,
        index: u32,
        locked: bool,
        master_wq: Handle<WaitQueue>,
        slave_wq: Handle<WaitQueue>,
    ) -> Self {
        Self {
            id,
            index,
            lock: GlobalLock::new(LockLevel::PipeOrSocket),
            inner: Mutex::new(PtyInner {
                ldisc: LineDiscipline::new(),
                locked,
                master_open: true,
                hung_up: false,
                pts_unpublished: false,
                slave_open_count: 0,
                slave_ever_opened: false,
                session: 0,
                packet_mode: false,
                pkt_status: 0,
                pending_signals: VecDeque::new(),
                pts_mode: 0o620,
                pts_uid: 0,
                pts_gid: 0,
            }),
            master_wq,
            slave_wq,
            master_listener: RwLock::new(None),
        }
    }

    pub(super) fn from_snapshot(
        state: CapturedPtyState,
        master_wq: Handle<WaitQueue>,
        slave_wq: Handle<WaitQueue>,
    ) -> Self {
        let ldisc = LineDiscipline::from_snapshot(
            state.termios,
            state.winsize,
            state.fg_pgrp,
            state.out_col,
            state.canon_line,
            state.slave_ready,
            state.master_read_buf,
        );
        Self {
            id: state.id,
            index: state.index,
            lock: GlobalLock::new(LockLevel::PipeOrSocket),
            inner: Mutex::new(PtyInner {
                ldisc,
                locked: state.locked,
                master_open: state.master_open,
                hung_up: state.hung_up,
                pts_unpublished: state.pts_unpublished,
                slave_open_count: 0,
                slave_ever_opened: state.slave_ever_opened,
                session: state.session,
                packet_mode: state.packet_mode,
                pkt_status: state.pkt_status,
                pending_signals: VecDeque::from(state.pending_signals),
                pts_mode: state.pts_mode & S_ALLPERMS,
                pts_uid: state.pts_uid,
                pts_gid: state.pts_gid,
            }),
            master_wq,
            slave_wq,
            master_listener: RwLock::new(None),
        }
    }

    /// Tell the master's listener, with no kernel lock held.
    pub(super) fn master_ready(&self, events: PollEvents) {
        let listener = self.master_listener.read().unwrap().clone();
        if let Some(l) = listener {
            l.on_ready(events);
        }
    }

    pub(super) fn tostop(&self) -> bool {
        let _guard = self.lock.read();
        (self.inner.lock().unwrap().ldisc.termios().c_lflag & TOSTOP) != 0
    }

    pub(super) fn session_and_fg(&self) -> (u32, i32) {
        let _guard = self.lock.read();
        let inner = self.inner.lock().unwrap();
        (inner.session, inner.ldisc.fg_pgrp())
    }

    #[inline]
    pub fn id(&self) -> u64 {
        self.id
    }

    #[inline]
    pub fn index(&self) -> u32 {
        self.index
    }

    #[inline]
    pub fn master_wait_queue(&self) -> Handle<WaitQueue> {
        self.master_wq
    }

    #[inline]
    pub fn slave_wait_queue(&self) -> Handle<WaitQueue> {
        self.slave_wq
    }

    /// Drain any recorded signal events queued on this PTY.
    pub fn take_signals(&self) -> Vec<PtySignalEvent> {
        let _guard = self.lock.write();
        self.inner
            .lock()
            .unwrap()
            .pending_signals
            .drain(..)
            .collect()
    }

    pub(super) fn record_signals(inner: &mut PtyInner, events: &[PtySignalEvent]) {
        for &ev in events {
            if inner.pending_signals.len() >= MAX_PENDING_SIGNAL_EVENTS {
                inner.pending_signals.pop_front();
            }
            inner.pending_signals.push_back(ev);
        }
    }

    pub fn poll_master(&self) -> PollEvents {
        let _guard = self.lock.read();
        let inner = self.inner.lock().unwrap();
        let mut ev = PollEvents::EMPTY;
        let has_pkt_status = inner.packet_mode && inner.pkt_status != 0;
        if has_pkt_status {
            ev |= PollEvents::IN | PollEvents::RDNORM | PollEvents::PRI;
        } else if inner.ldisc.master_readable_bytes() > 0 {
            ev |= PollEvents::IN | PollEvents::RDNORM;
        }
        let slave_hup = inner.slave_ever_opened && inner.slave_open_count == 0;
        if slave_hup {
            ev |= PollEvents::HUP;
        }
        if inner.ldisc.total_input_bytes() < PTY_BUF_CAPACITY {
            ev |= PollEvents::OUT | PollEvents::WRNORM;
        }
        ev
    }

    pub fn poll_slave(&self) -> PollEvents {
        let _guard = self.lock.read();
        let inner = self.inner.lock().unwrap();
        let mut ev = PollEvents::EMPTY;
        if inner.ldisc.slave_has_readable_data() {
            ev |= PollEvents::IN | PollEvents::RDNORM;
        }
        if !inner.master_open || inner.hung_up {
            ev |= PollEvents::HUP;
        } else if inner.ldisc.master_readable_bytes() + 2 <= PTY_BUF_CAPACITY {
            ev |= PollEvents::OUT | PollEvents::WRNORM;
        }
        ev
    }

    pub(super) fn try_read_master(
        &self,
        dst: &mut [u8],
        thread: &RegisteredThread,
        tasks: &TaskTables,
        epoll: &EpollRegistry,
    ) -> Result<usize, Errno> {
        let mut deferred = DeferredList::new();
        let res = {
            let _guard = self.lock.write();
            let mut inner = self.inner.lock().unwrap();
            let slave_hup = inner.slave_ever_opened && inner.slave_open_count == 0;
            let packet_mode = inner.packet_mode;
            let mut pkt_status = inner.pkt_status;
            let r =
                inner
                    .ldisc
                    .read_master_with_packet(dst, slave_hup, packet_mode, &mut pkt_status);
            inner.pkt_status = pkt_status;
            if matches!(r, Ok(n) if n > 0) && inner.master_open {
                let _ = tasks.wait_table().notify(
                    self.slave_wq,
                    PollEvents::OUT.with_norm_aliases().bits(),
                    thread,
                    &mut deferred,
                );
            }
            r
        };
        if !deferred.is_empty() {
            epoll.drain_deferred(thread, &mut deferred);
        }
        res
    }

    pub(super) fn try_write_master(
        &self,
        src: &[u8],
        thread: &RegisteredThread,
        tasks: &TaskTables,
        epoll: &EpollRegistry,
        sink: Option<&Arc<dyn PtySignalSink>>,
    ) -> Result<usize, Errno> {
        if src.is_empty() {
            return Ok(0);
        }
        let mut deferred = DeferredList::new();
        let (res, signals, echo) = {
            let _guard = self.lock.write();
            let mut inner = self.inner.lock().unwrap();
            let (consumed, sigs, echo, slave_in) = inner.ldisc.receive_from_master(self.index, src);
            if !sigs.is_empty() {
                Self::record_signals(&mut inner, &sigs);
            }
            if echo {
                let _ = tasks.wait_table().notify(
                    self.master_wq,
                    PollEvents::IN.with_norm_aliases().bits(),
                    thread,
                    &mut deferred,
                );
            }
            if slave_in && inner.ldisc.slave_should_wake_readers() {
                let _ = tasks.wait_table().notify(
                    self.slave_wq,
                    PollEvents::IN.with_norm_aliases().bits(),
                    thread,
                    &mut deferred,
                );
            }
            let r = if consumed > 0 {
                Ok(consumed)
            } else {
                Err(Errno::EAGAIN)
            };
            (r, sigs, echo)
        };
        // Strictly outside `PipeOrSocket (120)`!
        if !deferred.is_empty() {
            epoll.drain_deferred(thread, &mut deferred);
        }
        if echo {
            self.master_ready(PollEvents::IN);
        }
        deliver_signals_unlocked(tasks, thread, sink, &signals);
        res
    }

    pub(super) fn try_read_slave(
        &self,
        dst: &mut [u8],
        nonblock: bool,
        thread: &RegisteredThread,
        tasks: &TaskTables,
        epoll: &EpollRegistry,
    ) -> Result<usize, Errno> {
        let mut deferred = DeferredList::new();
        let res = {
            let _guard = self.lock.write();
            let mut inner = self.inner.lock().unwrap();
            let master_open = inner.master_open && !inner.hung_up;
            let r = inner.ldisc.read_slave(dst, nonblock, master_open);
            if matches!(r, Ok(n) if n > 0) {
                let _ = tasks.wait_table().notify(
                    self.master_wq,
                    PollEvents::OUT.with_norm_aliases().bits(),
                    thread,
                    &mut deferred,
                );
            }
            r
        };
        if !deferred.is_empty() {
            epoll.drain_deferred(thread, &mut deferred);
        }
        if matches!(res, Ok(n) if n > 0) {
            self.master_ready(PollEvents::OUT);
        }
        res
    }

    pub(super) fn try_write_slave(
        &self,
        src: &[u8],
        thread: &RegisteredThread,
        tasks: &TaskTables,
        epoll: &EpollRegistry,
    ) -> Result<usize, Errno> {
        if src.is_empty() {
            return Ok(0);
        }
        let mut deferred = DeferredList::new();
        let res = {
            let _guard = self.lock.write();
            let mut inner = self.inner.lock().unwrap();
            if !inner.master_open || inner.hung_up {
                Err(Errno::EIO)
            } else {
                let consumed = inner.ldisc.transmit_from_slave(src);
                if consumed > 0 {
                    let _ = tasks.wait_table().notify(
                        self.master_wq,
                        PollEvents::IN.with_norm_aliases().bits(),
                        thread,
                        &mut deferred,
                    );
                    Ok(consumed)
                } else {
                    Err(Errno::EAGAIN)
                }
            }
        };
        if !deferred.is_empty() {
            epoll.drain_deferred(thread, &mut deferred);
        }
        if res.is_ok() {
            self.master_ready(PollEvents::IN);
        }
        res
    }
}

/// Terminal signals come from the kernel (`SI_KERNEL`), as on Linux.
pub(super) fn kernel_siginfo() -> SigInfo {
    SigInfo {
        code: SI_KERNEL,
        ..SigInfo::default()
    }
}

/// Queue each signal to its process group, then tell `sink`.
pub(super) fn deliver_signals_unlocked(
    tasks: &TaskTables,
    thread: &RegisteredThread,
    sink: Option<&Arc<dyn PtySignalSink>>,
    signals: &[PtySignalEvent],
) {
    if signals.is_empty() {
        return;
    }
    assert_eq!(
        held_lock_count(),
        0,
        "PTY signals must be sent with zero kernel locks held (holding {})",
        held_lock_count()
    );
    for &ev in signals {
        if ev.pgrp > 0 {
            let _ = tasks.kill_process_group(ev.pgrp as u32, ev.signo, kernel_siginfo(), thread);
        }
        if let Some(s) = sink {
            s.on_signal(ev);
        }
    }
}
