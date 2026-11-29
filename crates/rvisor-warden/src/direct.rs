//! Direct standalone ELF execution mode (`rvisor-warden --run <elf-path> [-- <guest-args...>]`).
//!
//! Used by `rvisor-conformance` and `rvisor-bench` (Issue #6): loads a static ELF
//! directly without a control socket or blob directory, streams guest console output
//! to stdout, forwards host `SIGTERM`/`SIGINT` cleanly to the guest, and returns the
//! guest's exit code (`128 + signo` on uncaught fatal signal).

use std::io::{self, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rvisor_kernel_abi::signal::{SIGINT, SIGTERM};
use rvisor_kernel_sys::TaskExit;

use crate::cli::DirectRunArgs;
use crate::error::WardenError;
use crate::image::{ResolvedColdBoot, resolve_direct_elf};
use crate::runtime::RunningSandbox;

const SIGNAL_POLL_SLICE: Duration = Duration::from_millis(20);

/// Execute `<elf-path>` directly on the host's native platform backend and return
/// the process exit code (`0..=255`, or `128 + signo` on fatal signal).
pub fn run_direct(args: &DirectRunArgs) -> Result<i32, WardenError> {
    run_direct_with_launcher(args, RunningSandbox::launch_native)
}

/// Execute `<elf-path>` with an injectable sandbox launcher (supports portable
/// in-process unit and integration tests alongside native execution).
pub fn run_direct_with_launcher<F>(
    args: &DirectRunArgs,
    mut launcher: F,
) -> Result<i32, WardenError>
where
    F: FnMut(ResolvedColdBoot) -> Result<RunningSandbox, WardenError>,
{
    let boot = resolve_direct_elf(&args.elf_path, &args.guest_args)?;
    let mut sandbox = launcher(boot)?;
    let signals = DirectSignalForwarder::install();

    let mut sigterm_forwarded = false;
    let mut sigint_forwarded = false;

    let completion = loop {
        if signals.take_sigterm() {
            if !sigterm_forwarded {
                sigterm_forwarded = true;
                let _ = sandbox.send_signal(SIGTERM);
            } else {
                let _ = sandbox.send_sigkill();
            }
        }
        if signals.take_sigint() {
            if !sigint_forwarded {
                sigint_forwarded = true;
                let _ = sandbox.send_signal(SIGINT);
            } else {
                let _ = sandbox.send_sigkill();
            }
        }

        if let Some(comp) = sandbox.recv_completion_timeout(SIGNAL_POLL_SLICE) {
            break comp;
        }
    };

    let _ = io::stdout().flush();
    let _ = io::stderr().flush();

    match completion.result {
        Ok(exit) => Ok(task_exit_to_process_code(exit)),
        Err(err) => Err(WardenError::RunLoop(err)),
    }
}

/// Convert a guest [`TaskExit`] to a POSIX process exit status (`128 + signo` on signal).
#[inline]
pub const fn task_exit_to_process_code(exit: TaskExit) -> i32 {
    match exit {
        TaskExit::Exited(code) | TaskExit::GroupExited(code) => code & 0xFF,
        TaskExit::Signaled { signo, .. } => 128 + (signo & 0x7F),
    }
}

struct DirectSignalForwarder {
    sigterm: Arc<AtomicBool>,
    sigint: Arc<AtomicBool>,
    #[cfg(unix)]
    ids: Vec<signal_hook::SigId>,
}

impl DirectSignalForwarder {
    fn install() -> Self {
        let sigterm = Arc::new(AtomicBool::new(false));
        let sigint = Arc::new(AtomicBool::new(false));
        #[cfg(unix)]
        let mut ids = Vec::with_capacity(2);
        #[cfg(unix)]
        {
            if let Ok(id) =
                signal_hook::flag::register(signal_hook::consts::SIGTERM, Arc::clone(&sigterm))
            {
                ids.push(id);
            }
            if let Ok(id) =
                signal_hook::flag::register(signal_hook::consts::SIGINT, Arc::clone(&sigint))
            {
                ids.push(id);
            }
        }
        Self {
            sigterm,
            sigint,
            #[cfg(unix)]
            ids,
        }
    }

    fn take_sigterm(&self) -> bool {
        self.sigterm.swap(false, Ordering::AcqRel)
    }

    fn take_sigint(&self) -> bool {
        self.sigint.swap(false, Ordering::AcqRel)
    }
}

impl Drop for DirectSignalForwarder {
    fn drop(&mut self) {
        #[cfg(unix)]
        for id in self.ids.drain(..) {
            signal_hook::low_level::unregister(id);
        }
    }
}
