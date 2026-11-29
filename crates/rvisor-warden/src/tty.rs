//! `--tty`: the guest console as a terminal.
//!
//! [`TtyConsole`] opens a guest pty, gives init the slave as fds 0/1/2 and its
//! controlling terminal, and pumps the master: warden stdin in, the `Host`
//! console sink (warden stdout) out. Echo, line editing, `^C`/`^Z` and job
//! control are the guest kernel's line discipline. [`HostTerminal`] is the other
//! side: when the warden's own stdin is a terminal it is put in raw mode for the
//! life of the sandbox and its window size is copied into the guest pty.

use std::io::IsTerminal;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::host;
use rvisor_kernel_fs::{
    FdTable, ICANON, OpenFlags, PollEvents, PtyIoctl, PtyIoctlResult, ReadinessListener, VEOF, Vfs,
    Winsize,
};
use rvisor_kernel_table::RegisteredThread;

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
            _ => Err(format!("expected <rows>x<cols> (for example 24x80), got `{s}`")),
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

#[derive(Default)]
struct PumpState {
    dirty: bool,
    stop: bool,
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

    /// Block until poked; returns `(stop, pending resize)`.
    fn wait(&self) -> (bool, Option<TtySize>) {
        let mut st = self.lock();
        while !st.dirty {
            st = self.cv.wait(st).unwrap_or_else(PoisonError::into_inner);
        }
        st.dirty = false;
        (st.stop, st.resize.take())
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

/// The guest pty of one sandbox and the thread pumping its master.
pub(crate) struct TtyConsole {
    pty_id: u64,
    master: Arc<FdTable>,
    wake: Arc<PumpWake>,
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
            vfs.open(thread, fs.fs_ctx(), fds, slave.as_bytes(), OpenFlags::RDWR, 0)?;
            vfs.dup(thread, fds, 0)?;
            vfs.dup(thread, fds, 0)?;
            vfs.set_controlling_tty(fs.fs_ctx(), Some(pty_id))?;
            let listener = Arc::clone(&wake) as Arc<dyn ReadinessListener>;
            vfs.pty_registry()
                .set_master_listener(pty_id, Some(listener))?;
            Ok(pty_id)
        })();
        let pump = opened.map_err(err("open the guest terminal")).and_then(|pty_id| {
            stdin_subscribe(Arc::downgrade(&wake) as _);
            wake.poke(|_| {});
            let (vfs, master, wake) = (Arc::clone(vfs), Arc::clone(&master), Arc::clone(&wake));
            thread::Builder::new()
                .name("warden-tty".into())
                .spawn(move || pump(&vfs, &master, &wake))
                .map(|pump| (pty_id, pump))
                .map_err(WardenError::ThreadSpawn)
        });
        match pump {
            Ok((pty_id, pump)) => Ok(Self {
                pty_id,
                master,
                wake,
                pump: Some(pump),
            }),
            Err(e) => {
                vfs.close_all_fds(thread, &master);
                Err(e)
            }
        }
    }

    /// Init (`tgid`) is the session leader that owns the terminal.
    pub(crate) fn attach_init(&self, vfs: &Vfs, tgid: u32) {
        let _ = vfs
            .pty_registry()
            .set_session(self.pty_id, tgid, tgid as i32);
    }

    pub(crate) fn handle(&self) -> TtyHandle {
        TtyHandle(Arc::clone(&self.wake))
    }

    /// Stop the pump, write what the master still holds, close the master.
    /// Call once every guest task is gone.
    pub(crate) fn shutdown(mut self, vfs: &Vfs, thread: &RegisteredThread) {
        self.wake.poke(|st| st.stop = true);
        if let Some(pump) = self.pump.take() {
            let _ = pump.join();
        }
        let mut chunk = vec![0u8; 4096];
        while let Ok(n @ 1..) = vfs.read(thread, &self.master, MASTER, &mut chunk) {
            host().write_console(&chunk[..n]);
        }
        vfs.close_all_fds(thread, &self.master);
    }
}

/// Host stdin -> master input, master output -> host console, until stopped.
/// Never holds a kernel lock across host I/O and is offline for quiescence
/// while it waits or writes to the host.
fn pump(vfs: &Vfs, master: &FdTable, wake: &PumpWake) {
    let mut thread = vfs.quiescence().register();
    let stdin_is_terminal = std::io::stdin().is_terminal();
    let mut chunk = vec![0u8; 4096];
    let mut input: Vec<u8> = Vec::new();
    let mut input_open = true;
    loop {
        let (stop, resize) = thread.while_offline(|| wake.wait());
        if stop {
            return;
        }
        if let Some(size) = resize {
            let _ = vfs.pty_ioctl(&thread, master, MASTER, PtyIoctl::TiocSWinsz(size.winsize()));
        }
        loop {
            if input.is_empty() && input_open {
                match stdin_read(&mut chunk) {
                    Ok(0) => {
                        input_open = false;
                        end_of_input(vfs, &thread, master, stdin_is_terminal, &mut input);
                    }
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
        let mut moved = 0;
        while moved < OUTPUT_BURST {
            match vfs.read(&thread, master, MASTER, &mut chunk) {
                Ok(n @ 1..) => {
                    thread.while_offline(|| host().write_console(&chunk[..n]));
                    moved += n;
                }
                _ => break,
            }
        }
        if moved >= OUTPUT_BURST {
            wake.poke(|_| {});
        }
        thread.quiesce();
    }
}

/// The warden's stdin ended. A terminal that went away hangs up the guest pty
/// (`SIGHUP`/`SIGCONT` to the session, readers see end of file). End of a pipe
/// or file is what `^D` is on a terminal: the guest reads everything sent
/// before it, then end of file.
fn end_of_input(
    vfs: &Vfs,
    thread: &RegisteredThread,
    master: &FdTable,
    hang_up: bool,
    input: &mut Vec<u8>,
) {
    if hang_up {
        let _ = vfs.close(thread, master, MASTER);
        return;
    }
    if let Ok(PtyIoctlResult::Termios(t)) = vfs.pty_ioctl(thread, master, MASTER, PtyIoctl::TcGets)
    {
        // In canonical mode the first `VEOF` ends a partial line, the second is the
        // end of file.
        let ends = if (t.c_lflag & ICANON) != 0 { 2 } else { 1 };
        input.extend([t.c_cc[VEOF]; 2].iter().take(ends));
    }
}

#[cfg(unix)]
mod host_terminal {
    use std::io::stdin;
    use std::sync::{Mutex, Once, PoisonError};

    use rustix::termios::{OptionalActions, Termios, tcgetattr, tcgetwinsize, tcsetattr};

    use super::*;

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
    use super::TtySize;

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
