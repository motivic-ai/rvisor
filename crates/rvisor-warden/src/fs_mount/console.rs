use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::host;
use rvisor_kernel_core::kind::WaitQueue;
use rvisor_kernel_fs::{
    EpollRegistry, FileOpContext, FileOps, OpenFlags, PollEvents, S_IFCHR, Stat, makedev,
};
use rvisor_kernel_table::{DeferredList, Handle};
use rvisor_kernel_task::TaskTables;

use super::{STDERR, STDIN, STDOUT};

const CONSOLE_OUTPUT_BUFFER_CAP: usize = 64 * 1024;
const CONSOLE_ATOMIC_WRITE_MAX: usize = 4096;

/// Guest console: fd 0 reads the warden's stdin through [`StdinPump`], fd 1 goes
/// through [`ConsoleOutputPump`] to the `Host` console sink (warden stdout), fd 2 to
/// the same or, with [`super::SandboxFsConfig::stderr_passthrough`], straight to stderr.
pub(super) struct ConsoleOps {
    pub(super) waker: Arc<StdinWaker>,
    pub(super) stdout_queue: Handle<WaitQueue>,
    pub(super) output: Arc<ConsoleOutputPump>,
    pub(super) stderr_passthrough: bool,
}

impl FileOps for ConsoleOps {
    fn read(&self, ctx: &FileOpContext<'_>, buf: &mut [u8]) -> Result<usize, Errno> {
        if ctx.backend_id != STDIN || !ctx.flags.is_readable() {
            return Err(Errno::EBADF);
        }
        self.waker.subscribe();
        stdin_pump().read(buf)
    }

    fn write(&self, ctx: &FileOpContext<'_>, data: &[u8]) -> Result<usize, Errno> {
        if !ctx.flags.is_writable() {
            return Err(Errno::EBADF);
        }
        match ctx.backend_id {
            STDERR if self.stderr_passthrough => {
                let mut err = io::stderr().lock();
                let _ = err.write_all(data);
                let _ = err.flush();
                Ok(data.len())
            }
            STDOUT | STDERR => self
                .output
                .write(data, ctx.flags.contains(OpenFlags::NONBLOCK)),
            _ => Err(Errno::EBADF),
        }
    }

    fn poll_readiness(&self, ctx: &FileOpContext<'_>) -> PollEvents {
        match ctx.backend_id {
            STDIN => STDIN_PUMP
                .get()
                .map_or(PollEvents::empty(), StdinPump::readiness),
            STDERR if self.stderr_passthrough => PollEvents::OUT,
            STDOUT | STDERR => self.output.readiness(),
            _ => PollEvents::empty(),
        }
    }

    fn wait_queues(&self, ctx: &FileOpContext<'_>) -> Vec<Handle<WaitQueue>> {
        match ctx.backend_id {
            STDIN => {
                self.waker.subscribe();
                vec![self.waker.queue]
            }
            STDERR if self.stderr_passthrough => Vec::new(),
            STDOUT | STDERR => vec![self.stdout_queue],
            _ => Vec::new(),
        }
    }

    fn supports_epoll(&self, _ctx: &FileOpContext<'_>) -> bool {
        true
    }

    fn stat(&self, _ctx: &FileOpContext<'_>) -> Result<Stat, Errno> {
        Ok(Stat {
            mode: S_IFCHR | 0o620,
            nlink: 1,
            rdev: makedev(5, 1),
            blksize: 1024,
            ..Stat::default()
        })
    }
}

pub(super) struct StdoutWaker {
    pub(super) tasks: Arc<TaskTables>,
    pub(super) epoll: Arc<EpollRegistry>,
    pub(super) queue: Handle<WaitQueue>,
}

impl StdoutWaker {
    fn wake(&self) {
        let thread = self.tasks.quiescence().register();
        let mut deferred = DeferredList::new();
        let _ = self.tasks.wait_table().notify(
            self.queue,
            (PollEvents::OUT | PollEvents::WRNORM).bits(),
            &thread,
            &mut deferred,
        );
        self.epoll.drain_deferred(&thread, &mut deferred);
    }
}

/// Bounded buffer between guest console writes and the host sink, drained by one host
/// thread, so a stalled reader of the warden's stdout blocks a guest write as an
/// interruptible guest wait and never a host thread that runs guest tasks.
pub(crate) struct ConsoleOutputPump {
    state: Mutex<ConsoleOutputState>,
    data_cv: Condvar,
    drained_cv: Condvar,
    waker: Weak<StdoutWaker>,
}

struct ConsoleOutputState {
    buf: Vec<u8>,
    closing: bool,
    discard: bool,
    exited: bool,
    notify_space: bool,
    thread: Option<JoinHandle<()>>,
}

impl ConsoleOutputPump {
    pub(super) fn new(waker: Weak<StdoutWaker>) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(ConsoleOutputState {
                buf: Vec::new(),
                closing: false,
                discard: false,
                exited: false,
                notify_space: false,
                thread: None,
            }),
            data_cv: Condvar::new(),
            drained_cv: Condvar::new(),
            waker,
        })
    }

    fn lock(&self) -> MutexGuard<'_, ConsoleOutputState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(self: &Arc<Self>, data: &[u8], nonblock: bool) -> Result<usize, Errno> {
        if data.is_empty() {
            return Ok(0);
        }
        let mut st = self.lock();
        if st.discard || st.closing {
            return Ok(data.len());
        }
        let avail = CONSOLE_OUTPUT_BUFFER_CAP.saturating_sub(st.buf.len());
        // Keep short writes atomic (like PIPE_BUF) and avoid short blocking writes up to cap.
        let need = if data.len() <= CONSOLE_ATOMIC_WRITE_MAX {
            data.len()
        } else if nonblock {
            1
        } else {
            data.len().min(CONSOLE_OUTPUT_BUFFER_CAP)
        };
        if avail < need {
            st.notify_space = true;
            return Err(Errno::EAGAIN);
        }
        if st.thread.is_none() {
            let pump = Arc::clone(self);
            match thread::Builder::new()
                .name("warden-stdout".into())
                .spawn(move || pump.run())
            {
                Ok(handle) => {
                    st.buf.reserve(CONSOLE_OUTPUT_BUFFER_CAP);
                    st.thread = Some(handle);
                }
                Err(_) => {
                    drop(st);
                    host().write_console(data);
                    return Ok(data.len());
                }
            }
        }
        let n = data.len().min(avail);
        let was_empty = st.buf.is_empty();
        st.buf.extend_from_slice(&data[..n]);
        if CONSOLE_OUTPUT_BUFFER_CAP.saturating_sub(st.buf.len()) < CONSOLE_ATOMIC_WRITE_MAX {
            st.notify_space = true;
        }
        drop(st);
        if was_empty {
            self.data_cv.notify_one();
        }
        Ok(n)
    }

    fn readiness(&self) -> PollEvents {
        let mut st = self.lock();
        if st.discard || st.closing {
            return PollEvents::OUT;
        }
        let avail = CONSOLE_OUTPUT_BUFFER_CAP.saturating_sub(st.buf.len());
        if avail >= CONSOLE_ATOMIC_WRITE_MAX {
            PollEvents::OUT
        } else {
            st.notify_space = true;
            PollEvents::empty()
        }
    }

    pub(crate) fn discard(&self) {
        let mut st = self.lock();
        st.discard = true;
        st.buf.clear();
        let wake = std::mem::take(&mut st.notify_space);
        drop(st);
        self.data_cv.notify_all();
        self.drained_cv.notify_all();
        if wake && let Some(waker) = self.waker.upgrade() {
            waker.wake();
        }
    }

    pub(crate) fn drain_within(&self, limit: Duration) {
        let mut timed_out = false;
        let handle = {
            let mut st = self.lock();
            st.closing = true;
            if st.thread.is_none() {
                return;
            }
            if st.discard {
                st.buf.clear();
                let _ = st.thread.take();
                return;
            }
            self.data_cv.notify_all();
            let (mut st, _) = self
                .drained_cv
                .wait_timeout_while(st, limit, |st| !st.discard && !st.exited)
                .unwrap_or_else(PoisonError::into_inner);
            if st.discard {
                st.buf.clear();
                let _ = st.thread.take();
                None
            } else if st.exited {
                st.thread.take()
            } else {
                timed_out = true;
                let _ = st.thread.take();
                None
            }
        };
        if timed_out {
            self.discard();
        } else if let Some(handle) = handle {
            let _ = handle.join();
        }
    }

    pub(crate) fn drain_and_stop(&self) {
        let handle = {
            let mut st = self.lock();
            st.closing = true;
            if st.thread.is_none() {
                return;
            }
            if st.discard {
                st.buf.clear();
                let _ = st.thread.take();
                return;
            }
            self.data_cv.notify_all();
            st = self
                .drained_cv
                .wait_while(st, |st| !st.discard && !st.exited)
                .unwrap_or_else(PoisonError::into_inner);
            if st.discard {
                st.buf.clear();
                let _ = st.thread.take();
                None
            } else {
                st.thread.take()
            }
        };
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }

    fn run(&self) {
        let mut scratch = Vec::with_capacity(CONSOLE_OUTPUT_BUFFER_CAP);
        loop {
            let wake_writers = {
                let mut st = self.lock();
                loop {
                    if st.discard {
                        st.buf.clear();
                        st.exited = true;
                        drop(st);
                        self.drained_cv.notify_all();
                        return;
                    }
                    if !st.buf.is_empty() {
                        break;
                    }
                    if st.closing {
                        st.exited = true;
                        drop(st);
                        self.drained_cv.notify_all();
                        return;
                    }
                    st = self
                        .data_cv
                        .wait(st)
                        .unwrap_or_else(PoisonError::into_inner);
                }
                std::mem::swap(&mut st.buf, &mut scratch);
                std::mem::take(&mut st.notify_space)
            };
            if wake_writers && let Some(waker) = self.waker.upgrade() {
                waker.wake();
            }
            host().write_console(&scratch);
            scratch.clear();
        }
    }
}

/// Told by the stdin pump thread when the warden's stdin has data or ended.
pub(crate) trait StdinWake: Send + Sync {
    fn wake(&self, events: PollEvents);
}

/// Subscribe to the process-wide stdin pump (starting it on first use).
pub(crate) fn stdin_subscribe(waker: Weak<dyn StdinWake>) {
    stdin_pump().lock().wakers.push(waker);
}

/// Take buffered stdin: `Ok(0)` at end of input, `EAGAIN` when there is none yet.
pub(crate) fn stdin_read(buf: &mut [u8]) -> Result<usize, Errno> {
    stdin_pump().read(buf)
}

/// Wakes one sandbox's stdin readers from the pump thread.
pub(super) struct StdinWaker {
    pub(super) tasks: Arc<TaskTables>,
    pub(super) epoll: Arc<EpollRegistry>,
    pub(super) queue: Handle<WaitQueue>,
    pub(super) subscribed: AtomicBool,
}

impl StdinWaker {
    fn subscribe(self: &Arc<Self>) {
        if !self.subscribed.swap(true, Ordering::AcqRel) {
            stdin_subscribe(Arc::downgrade(self) as _);
        }
    }
}

impl StdinWake for StdinWaker {
    fn wake(&self, events: PollEvents) {
        let thread = self.tasks.quiescence().register();
        let mut deferred = DeferredList::new();
        let _ = self
            .tasks
            .wait_table()
            .notify(self.queue, events.bits(), &thread, &mut deferred);
        self.epoll.drain_deferred(&thread, &mut deferred);
    }
}

const STDIN_BUFFER_CAP: usize = 64 * 1024;

static STDIN_PUMP: OnceLock<StdinPump> = OnceLock::new();

/// Process-wide reader of the warden's stdin, started on the first guest read of
/// fd 0. The host read blocks on this thread only; guests wait interruptibly on
/// their stdin wait queue, so signals and stop-the-world still reach them.
struct StdinPump {
    state: Mutex<StdinState>,
    space: Condvar,
}

#[derive(Default)]
struct StdinState {
    buf: VecDeque<u8>,
    eof: bool,
    wakers: Vec<Weak<dyn StdinWake>>,
}

fn stdin_pump() -> &'static StdinPump {
    STDIN_PUMP.get_or_init(|| {
        let spawned = thread::Builder::new()
            .name("warden-stdin".into())
            .spawn(|| stdin_pump().run());
        StdinPump {
            state: Mutex::new(StdinState {
                eof: spawned.is_err(),
                ..StdinState::default()
            }),
            space: Condvar::new(),
        }
    })
}

impl StdinPump {
    fn lock(&self) -> MutexGuard<'_, StdinState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn read(&self, buf: &mut [u8]) -> Result<usize, Errno> {
        let mut st = self.lock();
        if st.buf.is_empty() {
            return if st.eof { Ok(0) } else { Err(Errno::EAGAIN) };
        }
        let n = buf.len().min(st.buf.len());
        for (dst, src) in buf.iter_mut().zip(st.buf.drain(..n)) {
            *dst = src;
        }
        drop(st);
        self.space.notify_one();
        Ok(n)
    }

    fn readiness(&self) -> PollEvents {
        let st = self.lock();
        match (st.buf.is_empty(), st.eof) {
            (false, _) => PollEvents::IN,
            (true, true) => PollEvents::IN | PollEvents::HUP,
            (true, false) => PollEvents::empty(),
        }
    }

    fn run(&self) {
        let mut chunk = vec![0u8; 16 * 1024];
        let mut stdin = io::stdin();
        loop {
            {
                let mut st = self.lock();
                while st.buf.len() >= STDIN_BUFFER_CAP {
                    st = self.space.wait(st).unwrap_or_else(PoisonError::into_inner);
                }
            }
            let n = match stdin.read(&mut chunk) {
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    crate::tty::wait_stdin();
                    continue;
                }
                Err(_) => 0,
            };
            let wakers: Vec<Arc<dyn StdinWake>> = {
                let mut st = self.lock();
                if n == 0 {
                    st.eof = true;
                } else {
                    st.buf.extend(&chunk[..n]);
                }
                st.wakers.retain(|w| w.strong_count() > 0);
                st.wakers.iter().filter_map(Weak::upgrade).collect()
            };
            let events = if n == 0 {
                PollEvents::IN | PollEvents::HUP
            } else {
                PollEvents::IN
            };
            for waker in wakers {
                waker.wake(events);
            }
            if n == 0 {
                return;
            }
        }
    }
}
