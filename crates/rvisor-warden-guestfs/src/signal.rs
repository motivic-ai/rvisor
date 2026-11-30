//! Per-thread-group catchable event signal registration (`/run/rvisor/signal`).
//!
//! A process may request a catchable Linux signal to be raised on its thread group
//! whenever a `/run/rvisor/events` key advances (`cloned`, `resumed`, `maintenance`).
//! Registrations are scoped to the calling `Handle<ThreadGroup>`, cleared on `execve`,
//! and reject uncatchable signals (`SIGKILL`, `SIGSTOP`) with `EINVAL`.

use std::collections::HashMap;
use std::io::Write;
use std::sync::{Arc, Mutex, RwLock};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{
    FIRST_RT_SIGNAL, LAST_RT_SIGNAL, SI_KERNEL, SIGABRT, SIGALRM, SIGBUS, SIGCHLD, SIGCONT, SIGFPE,
    SIGHUP, SIGILL, SIGINT, SIGIO, SIGKILL, SIGPIPE, SIGPROF, SIGPWR, SIGQUIT, SIGSEGV, SIGSTOP,
    SIGSYS, SIGTERM, SIGTRAP, SIGTSTP, SIGTTIN, SIGTTOU, SIGURG, SIGUSR1, SIGUSR2, SIGVTALRM,
    SIGWINCH, SIGXCPU, SIGXFSZ, SigInfo,
};
use rvisor_kernel_core::kind::ThreadGroup;
use rvisor_kernel_fs::{AttrContext, AttrOps, AttrReadMode};
use rvisor_kernel_table::{Handle, RegisteredThread};
use rvisor_kernel_task::{TaskTables, is_uncatchable, is_valid_signal};

use crate::context::current_calling_context;
use crate::events::EventKey;

/// Sink notified whenever a `/run/rvisor/events` counter advances for any registered
/// `(ThreadGroup, EventKey)` pair.
pub trait GuestSignalSink: Send + Sync {
    /// Deliver catchable signal `signo` to `tg` because `event` advanced.
    fn raise_group_signal(&self, tg: Handle<ThreadGroup>, event: EventKey, signo: i32);
}

/// Shared registry mapping `(Handle<ThreadGroup>, EventKey) -> signo`.
pub(crate) struct SignalRegistry {
    entries: Mutex<HashMap<(Handle<ThreadGroup>, EventKey), i32>>,
    sink: RwLock<Option<Arc<dyn GuestSignalSink>>>,
}

impl SignalRegistry {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            entries: Mutex::new(HashMap::new()),
            sink: RwLock::new(None),
        })
    }

    /// Register a catchable signal `signo` for `(tg, event)` (or unregister when `signo == 0`).
    ///
    /// Rejects invalid `ThreadGroup` handles with [`Errno::ESRCH`], and rejects out-of-range
    /// signal numbers and uncatchable signals (`SIGKILL`, `SIGSTOP`) with [`Errno::EINVAL`].
    pub(crate) fn register(
        &self,
        tg: Handle<ThreadGroup>,
        event: EventKey,
        signo: i32,
    ) -> Result<(), Errno> {
        self.register_batch(tg, &[(event, signo)])
    }

    /// Atomically validate and apply a batch of `(event, signo)` signal updates for `tg`
    /// under a single lock acquisition.
    ///
    /// Rejects `!tg.is_valid()` with [`Errno::ESRCH`] and invalid/uncatchable signals with
    /// [`Errno::EINVAL`] without mutating any entries.
    pub(crate) fn register_batch(
        &self,
        tg: Handle<ThreadGroup>,
        commands: &[(EventKey, i32)],
    ) -> Result<(), Errno> {
        if !tg.is_valid() {
            return Err(Errno::ESRCH);
        }
        for &(_, signo) in commands {
            if signo != 0 && (!is_valid_signal(signo) || is_uncatchable(signo)) {
                return Err(Errno::EINVAL);
            }
        }
        let mut guard = self.entries.lock().unwrap();
        for &(event, signo) in commands {
            if signo == 0 {
                guard.remove(&(tg, event));
            } else {
                guard.insert((tg, event), signo);
            }
        }
        Ok(())
    }

    /// Remove a single `(tg, event)` signal registration.
    pub(crate) fn unregister(&self, tg: Handle<ThreadGroup>, event: EventKey) -> Option<i32> {
        self.entries.lock().unwrap().remove(&(tg, event))
    }

    /// Clear all signal registrations belonging to `tg` (invoked on `execve` and group exit).
    pub(crate) fn clear_thread_group(&self, tg: Handle<ThreadGroup>) {
        self.entries
            .lock()
            .unwrap()
            .retain(|(k_tg, _), _| *k_tg != tg);
    }

    /// Return all registered `(EventKey, signo)` pairs for `tg` in canonical key order.
    pub(crate) fn registered_for_group(&self, tg: Handle<ThreadGroup>) -> Vec<(EventKey, i32)> {
        if !tg.is_valid() {
            return Vec::new();
        }
        let guard = self.entries.lock().unwrap();
        let mut out = Vec::new();
        for key in EventKey::ALL {
            if let Some(&signo) = guard.get(&(tg, key)) {
                out.push((key, signo));
            }
        }
        out
    }

    /// Return all `(ThreadGroup, signo)` targets subscribed to `event`.
    pub(crate) fn targets_for_event(&self, event: EventKey) -> Vec<(Handle<ThreadGroup>, i32)> {
        let guard = self.entries.lock().unwrap();
        guard
            .iter()
            .filter_map(|(&(tg, k), &signo)| (k == event).then_some((tg, signo)))
            .collect()
    }

    /// Export all registered `(ThreadGroup, EventKey, signo)` entries.
    pub(crate) fn export_entries(&self) -> Vec<(Handle<ThreadGroup>, EventKey, i32)> {
        let guard = self.entries.lock().unwrap();
        guard
            .iter()
            .map(|(&(tg, key), &signo)| (tg, key, signo))
            .collect()
    }

    /// Restore validated `(ThreadGroup, EventKey, signo)` entries.
    pub(crate) fn restore_entries(
        &self,
        entries: &[(Handle<ThreadGroup>, EventKey, i32)],
    ) -> Result<(), Errno> {
        for &(tg, _, signo) in entries {
            if !tg.is_valid() {
                return Err(Errno::ESRCH);
            }
            if !is_valid_signal(signo) || is_uncatchable(signo) {
                return Err(Errno::EINVAL);
            }
        }
        let mut guard = self.entries.lock().unwrap();
        for &(tg, key, signo) in entries {
            guard.insert((tg, key), signo);
        }
        Ok(())
    }

    /// Install or replace the [`GuestSignalSink`] invoked when events fire.
    pub(crate) fn set_sink(&self, sink: Option<Arc<dyn GuestSignalSink>>) {
        *self.sink.write().unwrap() = sink;
    }

    /// Dispatch signals for `event` to the configured [`GuestSignalSink`] outside all locks.
    pub(crate) fn dispatch(&self, event: EventKey) {
        let sink = self.sink.read().unwrap().clone();
        let Some(sink) = sink else {
            return;
        };
        let targets = self.targets_for_event(event);
        for (tg, signo) in targets {
            sink.raise_group_signal(tg, event, signo);
        }
    }

    /// Deliver all registered signals for `event` directly into [`TaskTables`] via
    /// [`TaskTables::queue_group_signal`], pruning stale thread groups (`ESRCH`).
    pub(crate) fn deliver_to_tasks(
        &self,
        tasks: &TaskTables,
        thread: &RegisteredThread,
        event: EventKey,
    ) -> usize {
        let targets = self.targets_for_event(event);
        let mut delivered = 0usize;
        let mut stale = Vec::new();
        for (tg, signo) in targets {
            if !tg.is_valid() {
                continue;
            }
            let info = SigInfo {
                signo,
                errno: 0,
                code: SI_KERNEL,
                _pad: 0,
                fields: [0u8; 112],
            };
            match tasks.queue_group_signal(tg, signo, info, thread) {
                Ok(_) => delivered += 1,
                Err(Errno::ESRCH) => stale.push(tg),
                Err(_) => {}
            }
        }
        if !stale.is_empty() {
            let mut guard = self.entries.lock().unwrap();
            guard.retain(|(tg, _), _| !stale.contains(tg));
        }
        delivered
    }
}

/// Parse a signal specification token (`0`/`none`/`clear`, decimal `1..=64`, or
/// standard signal name with/without `SIG` prefix). Rejects `SIGKILL` / `SIGSTOP`.
pub fn parse_signal_spec(token: &str) -> Result<i32, Errno> {
    if token.is_empty() {
        return Err(Errno::EINVAL);
    }
    if token.eq_ignore_ascii_case("none") || token.eq_ignore_ascii_case("clear") {
        return Ok(0);
    }
    if let Ok(num) = token.parse::<i32>() {
        if num == 0 {
            return Ok(0);
        }
        if !is_valid_signal(num) || is_uncatchable(num) {
            return Err(Errno::EINVAL);
        }
        return Ok(num);
    }

    let upper = token.to_ascii_uppercase();
    let name = upper.strip_prefix("SIG").unwrap_or(&upper);

    if let Some(rest) = name.strip_prefix("RTMIN") {
        let offset = if rest.is_empty() {
            0i32
        } else if let Some(off_str) = rest.strip_prefix('+') {
            off_str.parse::<i32>().map_err(|_| Errno::EINVAL)?
        } else {
            return Err(Errno::EINVAL);
        };
        if offset < 0 {
            return Err(Errno::EINVAL);
        }
        let signo = FIRST_RT_SIGNAL.checked_add(offset).ok_or(Errno::EINVAL)?;
        if signo > LAST_RT_SIGNAL {
            return Err(Errno::EINVAL);
        }
        return Ok(signo);
    }

    let signo = match name {
        "HUP" => SIGHUP,
        "INT" => SIGINT,
        "QUIT" => SIGQUIT,
        "ILL" => SIGILL,
        "TRAP" => SIGTRAP,
        "ABRT" | "IOT" => SIGABRT,
        "BUS" => SIGBUS,
        "FPE" => SIGFPE,
        "KILL" => SIGKILL,
        "USR1" => SIGUSR1,
        "SEGV" => SIGSEGV,
        "USR2" => SIGUSR2,
        "PIPE" => SIGPIPE,
        "ALRM" => SIGALRM,
        "TERM" => SIGTERM,
        "CHLD" | "CLD" => SIGCHLD,
        "CONT" => SIGCONT,
        "STOP" => SIGSTOP,
        "TSTP" => SIGTSTP,
        "TTIN" => SIGTTIN,
        "TTOU" => SIGTTOU,
        "URG" => SIGURG,
        "XCPU" => SIGXCPU,
        "XFSZ" => SIGXFSZ,
        "VTALRM" => SIGVTALRM,
        "PROF" => SIGPROF,
        "WINCH" => SIGWINCH,
        "IO" | "POLL" => SIGIO,
        "PWR" => SIGPWR,
        "SYS" => SIGSYS,
        _ => return Err(Errno::EINVAL),
    };

    if is_uncatchable(signo) {
        return Err(Errno::EINVAL);
    }
    Ok(signo)
}

fn parse_signal_commands(data: &[u8]) -> Result<Vec<(EventKey, i32)>, Errno> {
    let text = core::str::from_utf8(data).map_err(|_| Errno::EINVAL)?;
    let mut commands = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_ascii_whitespace();
        let raw_key = parts.next().ok_or(Errno::EINVAL)?;
        let raw_sig = parts.next().ok_or(Errno::EINVAL)?;
        if parts.next().is_some() {
            return Err(Errno::EINVAL);
        }
        let key = EventKey::parse(raw_key).ok_or(Errno::EINVAL)?;
        let signo = parse_signal_spec(raw_sig)?;
        commands.push((key, signo));
    }
    if commands.is_empty() {
        return Err(Errno::EINVAL);
    }
    Ok(commands)
}

/// `AttrOps` implementation for `/run/rvisor/signal` (`0o666`, per-`ThreadGroup`).
pub(crate) struct SignalAttr {
    registry: Arc<SignalRegistry>,
}

impl SignalAttr {
    pub(crate) fn new(registry: Arc<SignalRegistry>) -> Arc<Self> {
        Arc::new(Self { registry })
    }
}

impl AttrOps for SignalAttr {
    fn mode(&self) -> u32 {
        0o666
    }

    fn read_mode(&self) -> AttrReadMode {
        AttrReadMode::FreshOnOffsetZero
    }

    fn show(&self, _ctx: &AttrContext, out: &mut Vec<u8>) -> Result<(), Errno> {
        let tg = current_calling_context().thread_group;
        for (key, signo) in self.registry.registered_for_group(tg) {
            let _ = writeln!(out, "{} {}", key.as_str(), signo);
        }
        Ok(())
    }

    fn store(&self, _ctx: &AttrContext, data: &[u8]) -> Result<usize, Errno> {
        let commands = parse_signal_commands(data)?;
        let tg = current_calling_context().thread_group;
        self.registry.register_batch(tg, &commands)?;
        Ok(data.len())
    }
}
