//! `--tty`: the guest console as a terminal.
//!
//! [`TtyConsole`] opens a guest pty, gives init the slave as fds 0/1/2 and its
//! controlling terminal, and pumps the master: warden stdin in, the `Host`
//! console sink (warden stdout) out. Echo, line editing, `^C`/`^Z` and job
//! control are the guest kernel's line discipline. [`HostTerminal`] is the other
//! side: when the warden's own stdin is a terminal it is put in raw mode for the
//! life of the sandbox and its window size is copied into the guest pty.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::host;
use rvisor_kernel_fs::{
    FdTable, OpenFlags, PollEvents, PtyIoctl, PtyIoctlResult, ReadinessListener, Vfs, Winsize,
};
use rvisor_kernel_table::RegisteredThread;
use rvisor_warden_snapshot::SnapshotError;

use crate::error::WardenError;
use crate::fs_mount::{SandboxFs, StdinWake, stdin_read, stdin_subscribe};

/// Terminal size in character cells (`--tty-size <rows>x<cols>`).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct TtySize {
    pub rows: u16,
    pub cols: u16,
}

impl Default for TtySize {
    fn default() -> Self {
        Self { rows: 24, cols: 80 }
    }
}

impl TtySize {
    pub fn parse(s: &str) -> Result<Self, String> {
        let parsed = s.split_once(['x', 'X']).and_then(|(rows, cols)| {
            Some(Self {
                rows: rows.parse().ok()?,
                cols: cols.parse().ok()?,
            })
        });
        match parsed {
            Some(size) if size.rows > 0 && size.cols > 0 => Ok(size),
            _ => Err(format!(
                "expected <rows>x<cols> (for example 24x80), got `{s}`"
            )),
        }
    }

    fn winsize(self) -> Winsize {
        Winsize {
            ws_row: self.rows,
            ws_col: self.cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        }
    }
}

/// Master-side output moved per pump pass before input is looked at again.
const OUTPUT_BURST: usize = 64 * 1024;
const MASTER: u32 = 0;
/// After the warden's stdin ends, the terminal hangs up once the guest has read
/// what was sent and its output has been quiet this long...
const HANGUP_QUIET: Duration = Duration::from_millis(200);
/// ...or this long after the end of stdin, whichever comes first.
const HANGUP_MAX: Duration = Duration::from_secs(10);
/// Teardown waits this long for the pump to write out the last output; a stdout
/// nobody reads loses it.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

#[derive(Default)]
struct PumpState {
    dirty: bool,
    stop: bool,
    attached: bool,
    resize: Option<TtySize>,
}

/// What wakes the pump: master readiness, host stdin, a resize, shutdown.
#[derive(Default)]
struct PumpWake {
    state: Mutex<PumpState>,
    cv: Condvar,
}

impl PumpWake {
    fn lock(&self) -> MutexGuard<'_, PumpState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn poke(&self, f: impl FnOnce(&mut PumpState)) {
        let mut st = self.lock();
        f(&mut st);
        st.dirty = true;
        drop(st);
        self.cv.notify_one();
    }

    /// Block until poked or `timeout`; returns `(stop, attached)`.
    /// Pending resizes stay queued in `PumpState` until taken under `io_lock`.
    fn wait(&self, timeout: Option<Duration>) -> (bool, bool) {
        let mut st = self.lock();
        if !st.dirty {
            st = match timeout {
                Some(t) => {
                    self.cv
                        .wait_timeout(st, t)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                }
                None => self.cv.wait(st).unwrap_or_else(PoisonError::into_inner),
            };
        }
        st.dirty = false;
        (st.stop, st.attached)
    }

    fn take_resize(&self) -> Option<TtySize> {
        self.lock().resize.take()
    }
}

impl ReadinessListener for PumpWake {
    fn on_ready(&self, _events: PollEvents) {
        self.poke(|_| {});
    }
}

impl StdinWake for PumpWake {
    fn wake(&self, _events: PollEvents) {
        self.poke(|_| {});
    }
}

/// Resizes a running sandbox's terminal.
#[derive(Clone)]
pub struct TtyHandle(Arc<PumpWake>);

impl TtyHandle {
    /// Set the guest pty's window size; its foreground group gets `SIGWINCH`.
    pub fn resize(&self, size: TtySize) {
        self.0.poke(|st| st.resize = Some(size));
    }
}

/// Snapshot-side handle that quiesces the console pump under `io_lock` and
/// applies any queued resize before task and VFS snapshot capture.
#[derive(Clone)]
pub(crate) struct TtySnapshotQuiesce {
    io_lock: Arc<Mutex<()>>,
    wake: Arc<PumpWake>,
    master: Weak<FdTable>,
}

impl TtySnapshotQuiesce {
    pub(crate) fn lock_and_flush_resize(
        &self,
        vfs: Option<&Vfs>,
        thread: &RegisteredThread,
    ) -> MutexGuard<'_, ()> {
        let guard = self.io_lock.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(size) = self.wake.take_resize()
            && let Some(vfs) = vfs
            && let Some(master) = self.master.upgrade()
        {
            let _ = vfs.pty_ioctl(
                thread,
                &master,
                MASTER,
                PtyIoctl::TiocSWinsz(size.winsize()),
            );
        }
        guard
    }

    #[cfg(test)]
    pub(crate) fn from_parts_for_test(master: &Arc<FdTable>) -> (Self, TtyHandle, Arc<Mutex<()>>) {
        let wake = Arc::new(PumpWake::default());
        let io_lock = Arc::new(Mutex::new(()));
        let quiesce = Self {
            io_lock: Arc::clone(&io_lock),
            wake: Arc::clone(&wake),
            master: Arc::downgrade(master),
        };
        (quiesce, TtyHandle(wake), io_lock)
    }
}

/// The guest pty of one sandbox and the thread pumping its master.
pub(crate) struct TtyConsole {
    pty_id: Option<u64>,
    master: Arc<FdTable>,
    wake: Arc<PumpWake>,
    io_lock: Arc<Mutex<()>>,
    pump: Option<JoinHandle<()>>,
}

impl TtyConsole {
    /// Open a pty, put its slave on guest fds 0/1/2 of `fs` and start the pump.
    pub(crate) fn install(
        fs: &SandboxFs,
        thread: &RegisteredThread,
        size: TtySize,
    ) -> Result<Self, WardenError> {
        let err = |context: &'static str| {
            move |errno| WardenError::Fs {
                context: context.to_owned(),
                errno,
            }
        };
        let vfs = fs.vfs();
        let master = FdTable::new(4);
        let wake = Arc::new(PumpWake::default());
        let io_lock = Arc::new(Mutex::new(()));
        let flags = OpenFlags::RDWR | OpenFlags::NONBLOCK;
        vfs.open(thread, fs.fs_ctx(), &master, b"/dev/ptmx", flags, 0)
            .map_err(err("open /dev/ptmx"))?;
        let ioctl = |req| vfs.pty_ioctl(thread, &master, MASTER, req);
        let opened = (|| {
            let (pty_id, _) = vfs.pty_of_fd(thread, &master, MASTER)?;
            ioctl(PtyIoctl::TiocSPtlck(false))?;
            ioctl(PtyIoctl::TiocSWinsz(size.winsize()))?;
            let PtyIoctlResult::U32(index) = ioctl(PtyIoctl::TiocGPtn)? else {
                return Err(Errno::EIO);
            };
            let slave = format!("/dev/pts/{index}");
            let fds = fs.fd_table();
            vfs.open(
                thread,
                fs.fs_ctx(),
                fds,
                slave.as_bytes(),
                OpenFlags::RDWR,
                0,
            )?;
            vfs.dup(thread, fds, 0)?;
            vfs.dup(thread, fds, 0)?;
            vfs.set_controlling_tty(fs.fs_ctx(), Some(pty_id))?;
            let listener = Arc::clone(&wake) as Arc<dyn ReadinessListener>;
            vfs.pty_registry()
                .set_master_listener(pty_id, Some(listener))?;
            Ok(pty_id)
        })();
        let pump = opened
            .map_err(err("open the guest terminal"))
            .and_then(|pty_id| {
                stdin_subscribe(Arc::downgrade(&wake) as _);
                wake.poke(|_| {});
                let (vfs, master, wake, io_lock) = (
                    Arc::clone(vfs),
                    Arc::clone(&master),
                    Arc::clone(&wake),
                    Arc::clone(&io_lock),
                );
                thread::Builder::new()
                    .name("warden-tty".into())
                    .spawn(move || pump(&vfs, &master, &wake, &io_lock))
                    .map(|pump| (pty_id, pump))
                    .map_err(WardenError::ThreadSpawn)
            });
        match pump {
            Ok((pty_id, pump)) => Ok(Self {
                pty_id: Some(pty_id),
                master,
                wake,
                io_lock,
                pump: Some(pump),
            }),
            Err(e) => {
                vfs.close_all_fds(thread, &master);
                Err(e)
            }
        }
    }

    /// Rebuild a `TtyConsole` over a restored console PTY without altering its
    /// snapshotted termios, window size, session, or foreground process group.
    pub(crate) fn restore(
        vfs: &Arc<Vfs>,
        thread: &RegisteredThread,
        pty_id: u64,
    ) -> Result<Self, WardenError> {
        let Some((_, true)) = vfs.pty_registry().pty_console_state(pty_id) else {
            return Err(WardenError::Snapshot(SnapshotError::InvalidManifest(
                format!("console pty {pty_id} missing or closed in VFS snapshot"),
            )));
        };
        let master = FdTable::new(4);
        let wake = Arc::new(PumpWake::default());
        let io_lock = Arc::new(Mutex::new(()));
        let flags = OpenFlags::RDWR | OpenFlags::NONBLOCK;
        let master_fd = vfs
            .open_restored_pty_master(thread, &master, pty_id, flags)
            .map_err(|errno| WardenError::Fs {
                context: "restore console pty master".to_owned(),
                errno,
            })?;
        debug_assert_eq!(master_fd, MASTER);
        let listener = Arc::clone(&wake) as Arc<dyn ReadinessListener>;
        if let Err(errno) = vfs
            .pty_registry()
            .set_master_listener(pty_id, Some(listener))
        {
            vfs.close_all_fds(thread, &master);
            return Err(WardenError::Fs {
                context: "attach restored console pty listener".to_owned(),
                errno,
            });
        }
        stdin_subscribe(Arc::downgrade(&wake) as _);
        wake.poke(|_| {});
        let (vfs_t, master_t, wake_t, io_lock_t) = (
            Arc::clone(vfs),
            Arc::clone(&master),
            Arc::clone(&wake),
            Arc::clone(&io_lock),
        );
        match thread::Builder::new()
            .name("warden-tty".into())
            .spawn(move || pump(&vfs_t, &master_t, &wake_t, &io_lock_t))
        {
            Ok(pump) => Ok(Self {
                pty_id: Some(pty_id),
                master,
                wake,
                io_lock,
                pump: Some(pump),
            }),
            Err(e) => {
                let _ = vfs.pty_registry().set_master_listener(pty_id, None);
                vfs.close_all_fds(thread, &master);
                Err(WardenError::ThreadSpawn(e))
            }
        }
    }

    /// Rebuild a closed `TtyConsole` when the snapshotted `--tty` sandbox had
    /// already closed and destroyed its console PTY before the snapshot.
    pub(crate) fn restore_closed() -> Self {
        Self {
            pty_id: None,
            master: FdTable::new(4),
            wake: Arc::new(PumpWake::default()),
            io_lock: Arc::new(Mutex::new(())),
            pump: None,
        }
    }

    pub(crate) fn pty_id(&self) -> Option<u64> {
        self.pty_id
    }

    pub(crate) fn snapshot_quiesce(&self) -> TtySnapshotQuiesce {
        TtySnapshotQuiesce {
            io_lock: Arc::clone(&self.io_lock),
            wake: Arc::clone(&self.wake),
            master: Arc::downgrade(&self.master),
        }
    }

    /// Init (`tgid`) is the session leader that owns the terminal.
    pub(crate) fn attach_init(&self, vfs: &Vfs, tgid: u32) {
        if let Some(pty_id) = self.pty_id {
            let _ = vfs.pty_registry().set_session(pty_id, tgid, tgid as i32);
        }
        self.wake.poke(|st| st.attached = true);
    }

    /// Mark a restored terminal attached without overwriting its snapshotted
    /// session or foreground process group.
    pub(crate) fn attach_restored(&self) {
        self.wake.poke(|st| st.attached = true);
    }

    pub(crate) fn handle(&self) -> TtyHandle {
        TtyHandle(Arc::clone(&self.wake))
    }

    /// Stop the pump once it has written what the master still holds, and close
    /// the master. Call once every guest task is gone. A stdout that does not
    /// drain within [`SHUTDOWN_GRACE`] keeps the rest and the pump thread.
    pub(crate) fn shutdown(mut self, vfs: &Vfs, thread: &RegisteredThread) {
        self.wake.poke(|st| st.stop = true);
        if let Some(pump) = self.pump.take() {
            let deadline = Instant::now() + SHUTDOWN_GRACE;
            while !pump.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            if pump.is_finished() {
                let _ = pump.join();
            } else {
                eprintln!(
                    "rvisor-warden: stdout is not draining; dropping the terminal's last output"
                );
            }
        }
        if let Some(pty_id) = self.pty_id {
            let _ = vfs.pty_registry().set_master_listener(pty_id, None);
        }
        vfs.close_all_fds(thread, &self.master);
    }
}

/// Host stdin -> master input, master output -> host console, until stopped.
/// Never holds a kernel lock across host I/O and is offline for quiescence
/// while it waits or writes to the host. When the warden's stdin ends it hangs
/// up the terminal, as a closed terminal does (`SIGHUP`/`SIGCONT` to the
/// session), once init owns it and the guest has read and answered the input.
fn pump(vfs: &Vfs, master: &FdTable, wake: &PumpWake, io_lock: &Mutex<()>) {
    let mut thread = vfs.quiescence().register();
    let mut chunk = vec![0u8; 4096];
    let mut input: Vec<u8> = Vec::new();
    let mut eof: Option<Instant> = None;
    let mut hung_up = false;
    let mut quiet_since = Instant::now();
    loop {
        let timeout = (eof.is_some() && !hung_up).then_some(HANGUP_QUIET / 4);
        let (stop, attached) = thread.while_offline(|| wake.wait(timeout));
        {
            let _io = io_lock.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(size) = wake.take_resize() {
                let _ = vfs.pty_ioctl(
                    &thread,
                    master,
                    MASTER,
                    PtyIoctl::TiocSWinsz(size.winsize()),
                );
            }
            loop {
                if input.is_empty() && eof.is_none() {
                    match stdin_read(&mut chunk) {
                        Ok(0) => eof = Some(Instant::now()),
                        Ok(n) => input.extend_from_slice(&chunk[..n]),
                        Err(_) => {}
                    }
                }
                if input.is_empty() {
                    break;
                }
                match vfs.write(&thread, master, MASTER, &input) {
                    Ok(n) => drop(input.drain(..n)),
                    Err(Errno::EAGAIN) => break,
                    Err(_) => input.clear(),
                }
            }
        }
        let burst = if stop { usize::MAX } else { OUTPUT_BURST };
        let mut moved = 0;
        while moved < burst {
            let n = {
                let _io = io_lock.lock().unwrap_or_else(PoisonError::into_inner);
                vfs.read(&thread, master, MASTER, &mut chunk)
                    .unwrap_or_default()
            };
            if n == 0 {
                break;
            }
            thread.while_offline(|| host().write_console(&chunk[..n]));
            moved += n;
        }
        if stop {
            return;
        }
        if moved >= OUTPUT_BURST {
            wake.poke(|_| {});
        }
        if let Some(ended) = eof
            && !hung_up
        {
            let _io = io_lock.lock().unwrap_or_else(PoisonError::into_inner);
            let unread = matches!(
                vfs.pty_ioctl(&thread, master, MASTER, PtyIoctl::TiocOutq),
                Ok(PtyIoctlResult::U32(1..))
            );
            if moved > 0 || unread || !input.is_empty() || !attached {
                quiet_since = Instant::now();
            }
            if attached && (quiet_since.elapsed() >= HANGUP_QUIET || ended.elapsed() >= HANGUP_MAX)
            {
                hung_up = true;
                let _ = vfs.close(&thread, master, MASTER);
            }
        }
        thread.quiesce();
    }
}

#[cfg(unix)]
mod host_terminal {
    use std::io::stdin;
    use std::sync::{Mutex, Once, PoisonError};

    use rustix::event::{PollFd, PollFlags, poll};
    use rustix::fd::AsFd;
    use rustix::io::Errno as HostErrno;
    use rustix::termios::{OptionalActions, Termios, tcgetattr, tcgetwinsize, tcsetattr};

    use super::*;

    fn wait_ready(fd: &impl AsFd, events: PollFlags) {
        let _ = poll(&mut [PollFd::new(fd, events)], None);
    }

    /// An inherited `O_NONBLOCK` stdin has no data yet: wait until it has.
    pub fn wait_stdin() {
        wait_ready(&stdin(), PollFlags::IN);
    }

    /// Write all of `bytes` to the warden's stdout, waiting out an inherited
    /// `O_NONBLOCK`; any other error (the reader is gone) drops the rest.
    pub fn write_stdout_all(mut bytes: &[u8]) {
        let out = std::io::stdout();
        while !bytes.is_empty() {
            match rustix::io::write(&out, bytes) {
                Ok(0) => return,
                Ok(n) => bytes = &bytes[n..],
                Err(HostErrno::INTR) => {}
                Err(HostErrno::AGAIN) => wait_ready(&out, PollFlags::OUT),
                Err(_) => return,
            }
        }
    }

    /// Termios to put back on the warden's stdin, while it is in raw mode.
    static SAVED: Mutex<Option<Termios>> = Mutex::new(None);

    /// Put the host terminal back the way [`HostTerminal::enter`] found it.
    pub fn restore_host_terminal() {
        let saved = SAVED.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(termios) = saved {
            let _ = tcsetattr(stdin(), OptionalActions::Now, &termios);
        }
    }

    /// The warden's own stdin when it is a terminal: raw until dropped (also on
    /// panic), and watched for `SIGWINCH`.
    pub struct HostTerminal {
        winch: Arc<AtomicBool>,
        winch_id: Option<signal_hook::SigId>,
    }

    impl HostTerminal {
        /// `None` when stdin is not a terminal.
        pub fn enter() -> Option<Self> {
            let mut raw = tcgetattr(stdin()).ok()?;
            *SAVED.lock().unwrap_or_else(PoisonError::into_inner) = Some(raw.clone());
            static HOOK: Once = Once::new();
            HOOK.call_once(|| {
                let previous = std::panic::take_hook();
                std::panic::set_hook(Box::new(move |info| {
                    restore_host_terminal();
                    previous(info);
                }));
            });
            raw.make_raw();
            let winch = Arc::new(AtomicBool::new(false));
            let winch_id =
                signal_hook::flag::register(signal_hook::consts::SIGWINCH, Arc::clone(&winch)).ok();
            let terminal = Self { winch, winch_id };
            tcsetattr(stdin(), OptionalActions::Now, &raw).ok()?;
            Some(terminal)
        }

        pub fn size(&self) -> Option<TtySize> {
            let ws = tcgetwinsize(stdin()).ok()?;
            (ws.ws_row > 0 && ws.ws_col > 0).then_some(TtySize {
                rows: ws.ws_row,
                cols: ws.ws_col,
            })
        }

        /// The new size if the host terminal was resized since the last call.
        pub fn take_resize(&self) -> Option<TtySize> {
            self.winch
                .swap(false, Ordering::AcqRel)
                .then(|| self.size())
                .flatten()
        }
    }

    impl Drop for HostTerminal {
        fn drop(&mut self) {
            restore_host_terminal();
            if let Some(id) = self.winch_id.take() {
                signal_hook::low_level::unregister(id);
            }
        }
    }
}

#[cfg(not(unix))]
mod host_terminal {
    use std::io::Write;

    use super::TtySize;

    pub fn wait_stdin() {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }

    pub fn write_stdout_all(bytes: &[u8]) {
        let _ = std::io::stdout().write_all(bytes);
    }

    pub fn restore_host_terminal() {}

    pub struct HostTerminal;

    impl HostTerminal {
        pub fn enter() -> Option<Self> {
            None
        }

        pub fn size(&self) -> Option<TtySize> {
            None
        }

        pub fn take_resize(&self) -> Option<TtySize> {
            None
        }
    }
}

pub use host_terminal::{HostTerminal, restore_host_terminal};
pub(crate) use host_terminal::{wait_stdin, write_stdout_all};
