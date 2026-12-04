//! A sandbox's console on the local terminal: the mechanism under `rvisor shell` and
//! `rvisor attach`.
//!
//! Three threads, each blocking on one thing: this one reads console frames and writes
//! stdout, one reads stdin and sends it, one waits for signals. Nothing is buffered beyond
//! one frame, so a guest that prints faster than the terminal takes it is slowed by TCP, and
//! input never waits behind output.

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::process;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use rustix::termios::{self, OptionalActions, Termios};
use rvisor_sdk::{AttachOptions, Client, ConsoleEvent, ConsoleWriter, Error, ExitReason, JobId};
use signal_hook::consts::{SIGHUP, SIGINT, SIGQUIT, SIGTERM, SIGWINCH};

use crate::cli::{EXIT_CONNECTION_LOST, retry_unavailable};

const EXIT_SIGNALS: [i32; 4] = [SIGHUP, SIGINT, SIGQUIT, SIGTERM];

static SAVED_TERMIOS: Mutex<Option<Termios>> = Mutex::new(None);

/// Taken for good by whichever leaves first, the signal thread or the session, so the
/// other cannot exit the process with a different status meanwhile.
static EXITING: Mutex<()> = Mutex::new(());

fn claim_exit() {
    std::mem::forget(EXITING.lock().unwrap_or_else(|e| e.into_inner()));
}

struct ClaimExitOnDrop;

impl Drop for ClaimExitOnDrop {
    fn drop(&mut self) {
        claim_exit();
    }
}

/// Put the terminal back as [`RawMode::enter`] found it. Safe to call from any thread, twice.
fn restore_terminal() {
    let saved = SAVED_TERMIOS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take();
    if let Some(saved) = saved {
        let _ = termios::tcsetattr(io::stdin(), OptionalActions::Now, &saved);
    }
}

struct RawMode;

impl RawMode {
    fn enter() -> io::Result<Self> {
        let saved = termios::tcgetattr(io::stdin())?;
        let mut raw = saved.clone();
        raw.make_raw();
        *SAVED_TERMIOS.lock().unwrap_or_else(|e| e.into_inner()) = Some(saved);
        let guard = Self;
        termios::tcsetattr(io::stdin(), OptionalActions::Now, &raw)?;
        let hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_terminal();
            hook(info);
        }));
        Ok(guard)
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        restore_terminal();
    }
}

/// A sandbox that must not outlive this command.
pub(crate) struct Ephemeral {
    client: Client,
    id: JobId,
    exited: AtomicBool,
}

impl Ephemeral {
    /// `client` should have short timeouts: it is used on the way out.
    pub(crate) fn new(client: Client, id: JobId) -> Self {
        Self {
            client,
            id,
            exited: AtomicBool::new(false),
        }
    }

    /// Terminate it, unless its main process has been seen to exit.
    pub(crate) fn terminate(&self) {
        if self.exited.load(Ordering::Acquire) {
            return;
        }
        match self.client.terminate_sandbox(self.id, None) {
            Ok(_) => {}
            Err(e) if e.is_not_found() => {}
            Err(e) => {
                let id = self.id.to_string();
                eprintln!(
                    "warning: could not terminate sandbox {id}: {e}; run `rvisor terminate {id}`"
                );
            }
        }
    }
}

struct TerminateOnDrop(Arc<Ephemeral>);

impl Drop for TerminateOnDrop {
    fn drop(&mut self) {
        self.0.terminate();
    }
}

/// Signals noted since [`Signals::install`]; a thread started by [`Signals::watch`] acts on
/// them.
pub(crate) struct Signals {
    wake: UnixStream,
    winch: Arc<AtomicBool>,
    exit: Vec<(i32, Arc<AtomicBool>)>,
}

impl Signals {
    /// From here on the exit signals no longer end the process by themselves.
    pub(crate) fn install() -> io::Result<Self> {
        let (wake, notify) = UnixStream::pair()?;
        let flag = |signal: i32| -> io::Result<Arc<AtomicBool>> {
            let flag = Arc::new(AtomicBool::new(false));
            signal_hook::flag::register(signal, Arc::clone(&flag))?;
            signal_hook::low_level::pipe::register(signal, notify.try_clone()?)?;
            Ok(flag)
        };
        let winch = flag(SIGWINCH)?;
        let exit = EXIT_SIGNALS
            .iter()
            .map(|&signal| Ok((signal, flag(signal)?)))
            .collect::<io::Result<Vec<_>>>()?;
        Ok(Self { wake, winch, exit })
    }

    /// The exit signal received so far, if any.
    pub(crate) fn exit_signal(&self) -> Option<i32> {
        self.exit
            .iter()
            .find(|(_, flag)| flag.load(Ordering::Acquire))
            .map(|(signal, _)| *signal)
    }

    /// Forward window-size changes; on an exit signal restore the terminal, terminate
    /// `ephemeral` and exit with 128 + the signal.
    fn watch(mut self, writer: ConsoleWriter, ephemeral: Option<Arc<Ephemeral>>) {
        // One sender of sizes, which reads the size when it sends, so the latest one wins and
        // the signal thread never waits on the stream.
        let (resized, resizes) = std::sync::mpsc::channel::<()>();
        let resize_writer = writer.clone();
        thread::spawn(move || {
            while resizes.recv().is_ok() {
                while resizes.try_recv().is_ok() {}
                send_window_size(&resize_writer);
            }
        });
        thread::spawn(move || {
            loop {
                if let Some(signal) = self.exit_signal() {
                    leave(&writer, ephemeral.as_deref(), 128 + signal, None);
                }
                if self.winch.swap(false, Ordering::AcqRel) {
                    let _ = resized.send(());
                }
                let mut woken = [0u8; 64];
                match self.wake.read(&mut woken) {
                    Ok(0) => return,
                    Err(e) if e.kind() != io::ErrorKind::Interrupted => return,
                    _ => {}
                }
            }
        });
    }
}

fn send_window_size(writer: &ConsoleWriter) {
    if let Ok(size) = termios::tcgetwinsize(io::stdin()) {
        let _ = writer.resize(size.ws_row, size.ws_col);
    }
}

/// End the session from a thread other than the one reading frames: restore the terminal,
/// close the stream, terminate `ephemeral` and exit the process with `code`.
fn leave(
    writer: &ConsoleWriter,
    ephemeral: Option<&Ephemeral>,
    code: i32,
    note: Option<&str>,
) -> ! {
    claim_exit();
    restore_terminal();
    writer.shutdown();
    if let Some(note) = note {
        eprintln!("{note}");
    }
    if let Some(ephemeral) = ephemeral {
        ephemeral.terminate();
    }
    process::exit(code);
}

/// ssh's escape: `~.` at the start of a line ends the session, `~~` sends one `~`, and a `~`
/// before anything else is sent with what follows it.
struct Escape {
    line_start: bool,
    tilde: bool,
}

impl Escape {
    /// Append to `out` what to send for `input`; `true` when the user asked to leave.
    fn feed(&mut self, input: &[u8], out: &mut Vec<u8>) -> bool {
        for &b in input {
            if std::mem::take(&mut self.tilde) {
                match b {
                    b'.' => return true,
                    b'~' => {
                        out.push(b'~');
                        self.line_start = false;
                        continue;
                    }
                    _ => out.push(b'~'),
                }
            } else if self.line_start && b == b'~' {
                self.tilde = true;
                continue;
            }
            out.push(b);
            self.line_start = b == b'\r' || b == b'\n';
        }
        false
    }
}

/// What `~.` leaves behind, for its note.
struct EscapeTo {
    id: JobId,
    ephemeral: Option<Arc<Ephemeral>>,
    kill_on_close: bool,
}

fn pump_stdin(writer: ConsoleWriter, escape: Option<EscapeTo>) {
    thread::spawn(move || {
        let mut stdin = io::stdin().lock();
        let mut buf = [0u8; 4096];
        let mut escaper = Escape {
            line_start: true,
            tilde: false,
        };
        let mut out = Vec::with_capacity(buf.len() + 1);
        loop {
            match stdin.read(&mut buf) {
                Ok(0) => {
                    let _ = writer.close_stdin();
                    return;
                }
                Ok(n) => {
                    let bytes = match &escape {
                        None => &buf[..n],
                        Some(to) => {
                            out.clear();
                            if escaper.feed(&buf[..n], &mut out) {
                                let _ = writer.send_stdin(&out);
                                let id = to.id.to_string();
                                let note = if to.ephemeral.is_some() {
                                    format!("rvisor: closed (~.); terminating sandbox {id}")
                                } else if to.kill_on_close {
                                    format!(
                                        "rvisor: closed (~.); the server ends sandbox {id} (--kill-on-close)"
                                    )
                                } else {
                                    format!(
                                        "rvisor: detached from sandbox {id} (~.); it keeps running"
                                    )
                                };
                                leave(
                                    &writer,
                                    to.ephemeral.as_deref(),
                                    EXIT_CONNECTION_LOST,
                                    Some(&note),
                                );
                            }
                            &out
                        }
                    };
                    if !bytes.is_empty() && writer.send_stdin(bytes).is_err() {
                        return;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return,
            }
        }
    });
}

pub(crate) fn stdin_is_tty() -> bool {
    termios::isatty(io::stdin())
}

/// Attach to `id` and stay until its main process exits; returns the status to exit with.
///
/// `raw` puts the local terminal in raw mode for the session, which is right when both it
/// and the guest's console are terminals. Without it the local terminal keeps its line
/// editing and its Ctrl-C. `ephemeral` is terminated on every way out but its own exit.
pub(crate) fn interact(
    client: &Client,
    id: JobId,
    options: &AttachOptions,
    raw: bool,
    signals: Signals,
    ephemeral: Option<Ephemeral>,
    attached: Option<rvisor_sdk::ConsoleSession>,
) -> Result<i32, Error> {
    let ephemeral = ephemeral.map(Arc::new);
    let _terminate = ephemeral.clone().map(TerminateOnDrop);
    let exited = ephemeral.clone();
    let attached = match attached {
        Some(session) => Ok(session),
        None => retry_unavailable(
            || client.attach_console(id, options),
            || signals.exit_signal().is_some(),
        ),
    };
    if let Some(signal) = signals.exit_signal() {
        return Ok(128 + signal);
    }
    let mut session = attached?;
    let writer = session.writer();
    let raw_mode = if raw { Some(RawMode::enter()?) } else { None };
    signals.watch(writer.clone(), ephemeral.clone());
    pump_stdin(
        writer.clone(),
        raw.then_some(EscapeTo {
            id,
            ephemeral,
            kill_on_close: options.kill_on_close,
        }),
    );
    let _claim = ClaimExitOnDrop;

    let mut stdout = io::stdout().lock();
    let mut started = false;
    loop {
        let event = match session.recv() {
            Ok(event) => event,
            Err(Error::Transport(e)) => {
                drop(raw_mode);
                eprintln!("rvisor: lost the console of sandbox {}: {e}", id);
                return Ok(EXIT_CONNECTION_LOST);
            }
            Err(e) => return Err(e),
        };
        match event {
            ConsoleEvent::Start { .. } => {
                if !std::mem::replace(&mut started, true) {
                    send_window_size(&writer);
                }
            }
            ConsoleEvent::Output(bytes) => {
                stdout.write_all(bytes)?;
                stdout.flush()?;
            }
            ConsoleEvent::Exit(exit) => {
                drop(raw_mode);
                if let Some(ephemeral) = &exited
                    && exit.reason != ExitReason::Moved as u8
                {
                    ephemeral.exited.store(true, Ordering::Release);
                }
                if exit.reason != ExitReason::Exited as u8
                    && exit.reason != ExitReason::Signaled as u8
                {
                    let reason_name = match exit.reason {
                        r if r == ExitReason::Moved as u8 => "moved".to_owned(),
                        r if r == ExitReason::Killed as u8 => "killed".to_owned(),
                        r if r == ExitReason::Failed as u8 => "failed".to_owned(),
                        other => format!("unknown({other})"),
                    };
                    eprintln!(
                        "rvisor: sandbox {} ended without exiting ({reason_name})",
                        id
                    );
                }
                return Ok(exit.status());
            }
        }
    }
}
