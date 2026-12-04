//! PTY ioctl dispatch, controlling-terminal/job-control helpers, and blocking I/O.

use std::sync::Arc;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{SIG_IGN, SIGCONT, SIGHUP, SIGTTIN, SIGTTOU};
use rvisor_kernel_core::HostError;
use rvisor_kernel_core::kind::Task;
use rvisor_kernel_table::{DeferredList, PrivateOwner, RegisteredThread};
use rvisor_kernel_task::{ClockId, Deadline, WaitKind, WaitResult, WakeKind};

use crate::abi::{OpenFlags, PollEvents};
use crate::ops::ReadinessListener;
use crate::pipe::TaskWaitGuard;

use super::pair::{Pty, deliver_signals_unlocked, kernel_siginfo};
use super::registry::PtyRegistry;
use super::termios::{
    FIONREAD, ICANON, PtyIoctl, PtyIoctlResult, PtySignalEvent, TIOCGPGRP, TIOCGPTLCK, TIOCGPTN,
    TIOCPKT_FLUSHREAD, TIOCPKT_FLUSHWRITE, TIOCSPGRP, TIOCSPTLCK, VMIN, VTIME,
};

impl PtyRegistry {
    /// Execute a typed PTY ioctl on either the master or slave end of `pty_id`.
    pub fn ioctl_typed(
        &self,
        pty_id: u64,
        is_master: bool,
        req: PtyIoctl,
        thread: &RegisteredThread,
    ) -> Result<PtyIoctlResult, Errno> {
        let pty = self.get(pty_id).ok_or(Errno::EBADF)?;
        let mut deferred = DeferredList::new();
        let mut emitted_signals = Vec::new();
        let mut master_out = false;
        let mut master_pkt = false;

        let res = {
            let _guard = pty.lock.write();
            let mut inner = pty.inner.lock().unwrap();
            match req {
                PtyIoctl::TcGets => Ok(PtyIoctlResult::Termios(inner.ldisc.termios())),
                PtyIoctl::TcSets(t) | PtyIoctl::TcSetsW(t) => {
                    inner.ldisc.set_termios(t, false);
                    if inner.ldisc.slave_should_wake_readers() {
                        let _ = self.tasks.wait_table().notify(
                            pty.slave_wq,
                            PollEvents::IN.with_norm_aliases().bits(),
                            thread,
                            &mut deferred,
                        );
                    }
                    Ok(PtyIoctlResult::Ok)
                }
                PtyIoctl::TcSetsF(t) => {
                    inner.ldisc.set_termios(t, true);
                    master_out = true;
                    let _ = self.tasks.wait_table().notify(
                        pty.master_wq,
                        PollEvents::OUT.with_norm_aliases().bits(),
                        thread,
                        &mut deferred,
                    );
                    Ok(PtyIoctlResult::Ok)
                }
                PtyIoctl::TiocGWinsz => Ok(PtyIoctlResult::Winsize(inner.ldisc.winsize())),
                PtyIoctl::TiocSWinsz(ws) => {
                    if let Some(ev) = inner.ldisc.set_winsize(pty.index, ws) {
                        Pty::record_signals(&mut inner, &[ev]);
                        emitted_signals.push(ev);
                    }
                    Ok(PtyIoctlResult::Ok)
                }
                PtyIoctl::TiocGPtn => {
                    if !is_master {
                        Err(Errno::ENOTTY)
                    } else {
                        Ok(PtyIoctlResult::U32(pty.index))
                    }
                }
                PtyIoctl::TiocSPtlck(lock) => {
                    if !is_master {
                        Err(Errno::ENOTTY)
                    } else {
                        inner.locked = lock;
                        Ok(PtyIoctlResult::Ok)
                    }
                }
                PtyIoctl::TiocGPtlck => {
                    if !is_master {
                        Err(Errno::ENOTTY)
                    } else {
                        Ok(PtyIoctlResult::U32(u32::from(inner.locked)))
                    }
                }
                PtyIoctl::TiocGPgrp => Ok(PtyIoctlResult::I32(inner.ldisc.fg_pgrp())),
                PtyIoctl::TiocSPgrp(pgrp) => {
                    inner.ldisc.set_fg_pgrp(pgrp)?;
                    Ok(PtyIoctlResult::Ok)
                }
                PtyIoctl::FionRead => {
                    let avail = if is_master {
                        inner.ldisc.master_readable_bytes()
                    } else {
                        inner.ldisc.slave_readable_bytes()
                    };
                    Ok(PtyIoctlResult::U32(avail.min(u32::MAX as usize) as u32))
                }
                PtyIoctl::TcFlush(raw_queue) => {
                    if raw_queue > 2 {
                        Err(Errno::EINVAL)
                    } else {
                        // The master's input is the slave's output and the reverse.
                        let queue = if is_master && raw_queue < 2 {
                            1 - raw_queue
                        } else {
                            raw_queue
                        };
                        inner.ldisc.flush(queue)?;
                        if queue != 1 {
                            master_out = true;
                            let _ = self.tasks.wait_table().notify(
                                pty.master_wq,
                                PollEvents::OUT.with_norm_aliases().bits(),
                                thread,
                                &mut deferred,
                            );
                        }
                        if queue != 0 {
                            let _ = self.tasks.wait_table().notify(
                                pty.slave_wq,
                                PollEvents::OUT.with_norm_aliases().bits(),
                                thread,
                                &mut deferred,
                            );
                        }
                        // Replica-side flushes report TIOCPKT flush status to the master.
                        if !is_master && inner.packet_mode {
                            let bits = match raw_queue {
                                0 => TIOCPKT_FLUSHREAD,
                                1 => TIOCPKT_FLUSHWRITE,
                                _ => TIOCPKT_FLUSHREAD | TIOCPKT_FLUSHWRITE,
                            };
                            inner.pkt_status |= bits;
                            master_pkt = true;
                            let _ = self.tasks.wait_table().notify(
                                pty.master_wq,
                                (PollEvents::IN | PollEvents::RDNORM | PollEvents::PRI).bits(),
                                thread,
                                &mut deferred,
                            );
                        }
                        Ok(PtyIoctlResult::Ok)
                    }
                }
                PtyIoctl::TiocOutq => {
                    let queued = if is_master {
                        inner.ldisc.total_input_bytes()
                    } else {
                        inner.ldisc.master_readable_bytes()
                    };
                    Ok(PtyIoctlResult::U32(queued.min(u32::MAX as usize) as u32))
                }
                PtyIoctl::TiocPkt(enable) => {
                    if !is_master {
                        Err(Errno::ENOTTY)
                    } else {
                        inner.packet_mode = enable;
                        inner.pkt_status = 0;
                        Ok(PtyIoctlResult::Ok)
                    }
                }
                PtyIoctl::TiocGPkt => {
                    if !is_master {
                        Err(Errno::ENOTTY)
                    } else {
                        Ok(PtyIoctlResult::U32(u32::from(inner.packet_mode)))
                    }
                }
            }
        };

        if !deferred.is_empty() {
            self.epoll.drain_deferred(thread, &mut deferred);
        }
        if master_out {
            pty.master_ready(PollEvents::OUT);
        }
        if master_pkt {
            pty.master_ready(PollEvents::IN | PollEvents::PRI);
        }
        let sink = self.current_sink();
        deliver_signals_unlocked(&self.tasks, thread, sink.as_ref(), &emitted_signals);
        res
    }

    /// `(session, foreground process group)` of `pty_id`; session `0` means it is
    /// nobody's controlling terminal.
    pub fn session(&self, pty_id: u64) -> Option<(u32, i32)> {
        Some(self.get(pty_id)?.session_and_fg())
    }

    /// The PTY that is the controlling terminal of session `sid`.
    pub fn session_tty(&self, sid: u32) -> Option<u64> {
        let ptys = self.ptys.read().unwrap();
        ptys.values()
            .find(|p| p.session_and_fg().0 == sid)
            .map(|p| p.id)
    }

    /// Make `pty_id` the controlling terminal of session `sid` with foreground
    /// process group `pgrp` (`TIOCSCTTY`; the caller checks who may).
    pub fn set_session(&self, pty_id: u64, sid: u32, pgrp: i32) -> Result<(), Errno> {
        let pty = self.get(pty_id).ok_or(Errno::EIO)?;
        let _guard = pty.lock.write();
        let mut inner = pty.inner.lock().unwrap();
        inner.session = sid;
        inner.ldisc.set_fg_pgrp(pgrp)
    }

    /// `pty_id` stops being a controlling terminal (its session leader exited or
    /// gave it up): sends `SIGHUP` followed by `SIGCONT` to the foreground process
    /// group if any.
    pub fn disassociate(&self, pty_id: u64, _on_exit: bool, thread: &RegisteredThread) {
        let Some(pty) = self.get(pty_id) else {
            return;
        };
        let fg = {
            let _guard = pty.lock.write();
            let mut inner = pty.inner.lock().unwrap();
            inner.session = 0;
            let fg = inner.ldisc.fg_pgrp();
            let _ = inner.ldisc.set_fg_pgrp(0);
            fg
        };
        if fg <= 0 {
            return;
        }
        let events = [
            PtySignalEvent {
                pty_index: pty.index,
                pgrp: fg,
                signo: SIGHUP,
            },
            PtySignalEvent {
                pty_index: pty.index,
                pgrp: fg,
                signo: SIGCONT,
            },
        ];
        let sink = self.current_sink();
        deliver_signals_unlocked(&self.tasks, thread, sink.as_ref(), &events);
    }

    /// `TIOCSTI`: push a single byte into the PTY input queue through the line
    /// discipline (with echo, reader wakeups, and `ISIG` signal generation).
    pub fn inject_input_byte(
        &self,
        pty_id: u64,
        byte: u8,
        thread: &RegisteredThread,
    ) -> Result<(), Errno> {
        let pty = self.get(pty_id).ok_or(Errno::EBADF)?;
        let sink = self.current_sink();
        match pty.try_write_master(&[byte], thread, &self.tasks, &self.epoll, sink.as_ref()) {
            Ok(_) | Err(Errno::EAGAIN) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// `TIOCVHANGUP`: hang up `pty_id`, disassociate its controlling session, wake
    /// waiters with `POLLHUP`, and deliver `SIGHUP` + `SIGCONT` to the foreground
    /// process group (and session leader if distinct). Returns the old session ID
    /// (`0` if none) so the caller can run `session_clear_tty`.
    pub fn vhangup(&self, pty_id: u64, thread: &RegisteredThread) -> u32 {
        let Some(pty) = self.get(pty_id) else {
            return 0;
        };
        let mut deferred = DeferredList::new();
        let (session, fg) = {
            let _guard = pty.lock.write();
            let mut inner = pty.inner.lock().unwrap();
            inner.hung_up = true;
            let session = std::mem::take(&mut inner.session);
            let fg = inner.ldisc.fg_pgrp();
            let _ = inner.ldisc.set_fg_pgrp(0);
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
            (session, fg)
        };
        if !deferred.is_empty() {
            self.epoll.drain_deferred(thread, &mut deferred);
        }
        pty.master_ready(PollEvents::HUP | PollEvents::IN);
        let sink = self.current_sink();
        if fg > 0 {
            let events = [
                PtySignalEvent {
                    pty_index: pty.index,
                    pgrp: fg,
                    signo: SIGHUP,
                },
                PtySignalEvent {
                    pty_index: pty.index,
                    pgrp: fg,
                    signo: SIGCONT,
                },
            ];
            deliver_signals_unlocked(&self.tasks, thread, sink.as_ref(), &events);
        }
        if session != 0 && session as i32 != fg {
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
        session
    }

    /// Linux `tty_check_change`: a task in a background process group of the
    /// session `pty_id` controls gets `signo` (`SIGTTIN`/`SIGTTOU`) sent to its
    /// group and `EINTR`, or `EIO` when the signal could not stop it (ignored or
    /// blocked `SIGTTIN`, orphaned group). Ignored or blocked `SIGTTOU` passes.
    pub fn check_job_control(
        &self,
        pty_id: u64,
        signo: i32,
        owner: &PrivateOwner<Task>,
        thread: &RegisteredThread,
    ) -> Result<(), Errno> {
        let Some(pty) = self.get(pty_id) else {
            return Ok(());
        };
        let (session, fg) = pty.session_and_fg();
        if session == 0 || fg <= 0 {
            return Ok(());
        }
        let Some(tg) = self
            .tasks
            .task_meta(thread, owner.handle())
            .map(|m| m.thread_group)
        else {
            return Ok(());
        };
        let Some((pgid, sid)) = self.tasks.thread_group_pgid_sid(tg) else {
            return Ok(());
        };
        if sid != session || pgid as i32 == fg {
            return Ok(());
        }
        let ignored = self.tasks.blocked_mask(owner).contains(signo)
            || self
                .tasks
                .sigaction(tg, signo, None, thread)
                .is_ok_and(|a| a.handler == SIG_IGN);
        if ignored {
            return if signo == SIGTTIN {
                Err(Errno::EIO)
            } else {
                Ok(())
            };
        }
        if self.tasks.is_orphaned_process_group(pgid) {
            return Err(Errno::EIO);
        }
        let sink = self.current_sink();
        let ev = PtySignalEvent {
            pty_index: pty.index,
            pgrp: pgid as i32,
            signo,
        };
        deliver_signals_unlocked(&self.tasks, thread, sink.as_ref(), &[ev]);
        Err(Errno::EINTR)
    }

    /// Install (or clear) the listener told, with no kernel lock held, when the
    /// master end of `pty_id` gains output (`IN`), input room (`OUT`) or loses its
    /// last slave (`HUP`). For a host thread that pumps the master without being
    /// a guest task.
    pub fn set_master_listener(
        &self,
        pty_id: u64,
        listener: Option<Arc<dyn ReadinessListener>>,
    ) -> Result<(), Errno> {
        let pty = self.get(pty_id).ok_or(Errno::EBADF)?;
        *pty.master_listener.write().unwrap() = listener;
        Ok(())
    }

    /// Execute scalar PTY ioctls via the raw `(cmd, arg)` `FileOps::ioctl` interface.
    pub fn ioctl_scalar(
        &self,
        pty_id: u64,
        is_master: bool,
        cmd: u64,
        arg: u64,
        thread: &RegisteredThread,
    ) -> Result<u64, Errno> {
        let req = match cmd {
            TIOCGPTN => PtyIoctl::TiocGPtn,
            TIOCSPTLCK => PtyIoctl::TiocSPtlck(arg != 0),
            TIOCGPTLCK => PtyIoctl::TiocGPtlck,
            TIOCGPGRP => PtyIoctl::TiocGPgrp,
            TIOCSPGRP => PtyIoctl::TiocSPgrp(arg as i32),
            FIONREAD => PtyIoctl::FionRead,
            _ => return Err(Errno::ENOTTY),
        };
        match self.ioctl_typed(pty_id, is_master, req, thread)? {
            PtyIoctlResult::Ok => Ok(0),
            PtyIoctlResult::U32(v) => Ok(v as u64),
            PtyIoctlResult::I32(v) => Ok(v as u32 as u64),
            _ => Ok(0),
        }
    }

    // -----------------------------------------------------------------------
    // Blocking read / write on master and slave ends
    // -----------------------------------------------------------------------

    pub fn read_blocking(
        &self,
        pty_id: u64,
        is_master: bool,
        flags: OpenFlags,
        buf: &mut [u8],
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
    ) -> Result<usize, Errno> {
        if !flags.is_readable() {
            return Err(Errno::EBADF);
        }
        let pty = self.get(pty_id).ok_or(Errno::EBADF)?;
        let nonblock = flags.contains(OpenFlags::NONBLOCK);

        if is_master {
            match pty.try_read_master(buf, thread, &self.tasks, &self.epoll) {
                Err(Errno::EAGAIN) if !nonblock => {}
                other => return other,
            }
            let task = owner.handle();
            let entry = self
                .tasks
                .wait_table()
                .attach(pty.master_wq, WakeKind::Task { task }, 0, 0, thread)
                .map_err(HostError::to_errno)?;
            let guard = TaskWaitGuard::new(&self.tasks, pty.master_wq, entry);
            let res = loop {
                let ticket = self.tasks.prepare_wait(task);
                match pty.try_read_master(buf, thread, &self.tasks, &self.epoll) {
                    Err(Errno::EAGAIN) => {}
                    other => break other,
                }
                match self.tasks.wait_with_ticket(
                    owner,
                    thread,
                    ticket,
                    WaitKind::Interruptible,
                    None,
                ) {
                    WaitResult::Woken | WaitResult::TimedOut => continue,
                    WaitResult::InterruptedBySignal => break Err(Errno::EINTR),
                    WaitResult::InterruptedByStop => break Err(Errno::ERESTARTNOINTR),
                }
            };
            guard.detach(thread);
            res
        } else {
            self.check_job_control(pty_id, SIGTTIN, owner, thread)?;
            match pty.try_read_slave(buf, nonblock, thread, &self.tasks, &self.epoll) {
                Err(Errno::EAGAIN) if !nonblock => {}
                other => return other,
            }

            // Compute optional `VTIME` deadline in raw mode (`!ICANON && VMIN == 0 && VTIME > 0`).
            let deadline: Option<Deadline> = {
                let _g = pty.lock.read();
                let t = pty.inner.lock().unwrap().ldisc.termios();
                if (t.c_lflag & ICANON) == 0 && t.c_cc[VMIN] == 0 && t.c_cc[VTIME] > 0 {
                    Some(
                        self.tasks
                            .clock_rebase()
                            .deadline_after(ClockId::Monotonic, t.c_cc[VTIME] as u64 * 100_000_000),
                    )
                } else {
                    None
                }
            };

            let task = owner.handle();
            let entry = self
                .tasks
                .wait_table()
                .attach(pty.slave_wq, WakeKind::Task { task }, 0, 0, thread)
                .map_err(HostError::to_errno)?;
            let guard = TaskWaitGuard::new(&self.tasks, pty.slave_wq, entry);
            let res = loop {
                let ticket = self.tasks.prepare_wait(task);
                match pty.try_read_slave(buf, false, thread, &self.tasks, &self.epoll) {
                    Err(Errno::EAGAIN) => {}
                    other => break other,
                }
                match self.tasks.wait_with_ticket(
                    owner,
                    thread,
                    ticket,
                    WaitKind::Interruptible,
                    deadline,
                ) {
                    WaitResult::Woken => continue,
                    WaitResult::TimedOut => break Ok(0),
                    WaitResult::InterruptedBySignal => break Err(Errno::EINTR),
                    WaitResult::InterruptedByStop => break Err(Errno::ERESTARTNOINTR),
                }
            };
            guard.detach(thread);
            res
        }
    }

    pub fn write_blocking(
        &self,
        pty_id: u64,
        is_master: bool,
        flags: OpenFlags,
        data: &[u8],
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
    ) -> Result<usize, Errno> {
        if !flags.is_writable() {
            return Err(Errno::EBADF);
        }
        if data.is_empty() {
            return Ok(0);
        }
        let pty = self.get(pty_id).ok_or(Errno::EBADF)?;
        if !is_master && pty.tostop() {
            self.check_job_control(pty_id, SIGTTOU, owner, thread)?;
        }
        let nonblock = flags.contains(OpenFlags::NONBLOCK);
        let sink = self.current_sink();

        let try_once = |slice: &[u8], t: &RegisteredThread| -> Result<usize, Errno> {
            if is_master {
                pty.try_write_master(slice, t, &self.tasks, &self.epoll, sink.as_ref())
            } else {
                pty.try_write_slave(slice, t, &self.tasks, &self.epoll)
            }
        };

        if nonblock {
            return try_once(data, thread);
        }

        let mut written = 0usize;
        match try_once(data, thread) {
            Ok(n) => {
                written += n;
                if written == data.len() {
                    return Ok(written);
                }
            }
            Err(Errno::EAGAIN) => {}
            Err(e) => return Err(e),
        }

        let wq = if is_master {
            pty.master_wq
        } else {
            pty.slave_wq
        };
        let task = owner.handle();
        let entry = self
            .tasks
            .wait_table()
            .attach(wq, WakeKind::Task { task }, 0, 0, thread)
            .map_err(HostError::to_errno)?;
        let guard = TaskWaitGuard::new(&self.tasks, wq, entry);

        let res = loop {
            let ticket = self.tasks.prepare_wait(task);
            match try_once(&data[written..], thread) {
                Ok(n) => {
                    written += n;
                    if written == data.len() {
                        break Ok(written);
                    }
                    continue;
                }
                Err(Errno::EAGAIN) => {}
                Err(e) => {
                    break if written > 0 { Ok(written) } else { Err(e) };
                }
            }
            match self
                .tasks
                .wait_with_ticket(owner, thread, ticket, WaitKind::Interruptible, None)
            {
                WaitResult::Woken | WaitResult::TimedOut => continue,
                WaitResult::InterruptedBySignal => {
                    break if written > 0 {
                        Ok(written)
                    } else {
                        Err(Errno::EINTR)
                    };
                }
                WaitResult::InterruptedByStop => {
                    break if written > 0 {
                        Ok(written)
                    } else {
                        Err(Errno::ERESTARTNOINTR)
                    };
                }
            }
        };

        guard.detach(thread);
        res
    }
}
