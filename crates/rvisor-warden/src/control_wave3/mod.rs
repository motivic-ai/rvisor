//! Wave 3A control-socket dispatchers for direct sandbox filesystem (`#2893`),
//! managed streaming/background exec handles (`#2894`), and graceful maintenance
//! notices (`#2903`).

pub(crate) mod exec;
pub(crate) mod fs;
pub(crate) mod maintenance;

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::JoinHandle;

use rvisor_kernel_abi::errno::Errno;

use crate::direct_fs::SandboxWriteStream;

/// Maximum byte length for wire error text sent by Wave 3 control handlers.
pub(crate) const MAX_WAVE3_ERROR_BYTES: usize = 4_096;

/// Target control-socket client and correlation ID for a reply or event stream.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct ClientReply {
    pub(crate) client_id: u64,
    pub(crate) correlation_id: u64,
}

/// Active watch entry tracked by [`Wave3ControlState`].
pub(crate) struct ActiveWatch {
    pub(crate) stop: Arc<AtomicBool>,
    pub(crate) exited: Arc<AtomicBool>,
}

/// Per-supervisor mutable state for Wave 3A streaming control operations
/// (open FS write streams, active FS watches, and background forwarder threads).
pub(crate) struct Wave3ControlState {
    next_stream_id: u64,
    next_watch_id: u64,
    pub(crate) write_streams: HashMap<(u64, u64), SandboxWriteStream>,
    pub(crate) watches: HashMap<(u64, u64), ActiveWatch>,
    pub(crate) active_fs_readers: Arc<AtomicUsize>,
    pub(crate) shutdown: Arc<AtomicBool>,
    bg_threads: Vec<JoinHandle<()>>,
}

impl Wave3ControlState {
    pub(crate) fn new() -> Self {
        Self {
            next_stream_id: 1,
            next_watch_id: 1,
            write_streams: HashMap::new(),
            watches: HashMap::new(),
            active_fs_readers: Arc::new(AtomicUsize::new(0)),
            shutdown: Arc::new(AtomicBool::new(false)),
            bg_threads: Vec::new(),
        }
    }

    pub(crate) fn alloc_stream_id(&mut self) -> u64 {
        let id = self.next_stream_id;
        self.next_stream_id = self.next_stream_id.wrapping_add(1).max(1);
        id
    }

    pub(crate) fn alloc_watch_id(&mut self) -> u64 {
        let id = self.next_watch_id;
        self.next_watch_id = self.next_watch_id.wrapping_add(1).max(1);
        id
    }

    pub(crate) fn prune_finished_threads(&mut self) {
        let mut i = 0;
        while i < self.bg_threads.len() {
            if self.bg_threads[i].is_finished() {
                let handle = self.bg_threads.swap_remove(i);
                let _ = handle.join();
            } else {
                i += 1;
            }
        }
    }

    pub(crate) fn push_bg_thread(&mut self, handle: JoinHandle<()>) {
        self.prune_finished_threads();
        self.bg_threads.push(handle);
    }

    pub(crate) fn prune_exited_watches(&mut self) {
        self.watches
            .retain(|_, watch| !watch.exited.load(Ordering::Acquire));
    }

    /// Drop all active write streams (cleaning up uncommitted atomic temps),
    /// signal all active watches and streaming threads to stop, and join them.
    pub(crate) fn shutdown(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        self.write_streams.clear();
        for (_, watch) in self.watches.drain() {
            watch.stop.store(true, Ordering::Release);
        }
        for handle in self.bg_threads.drain(..) {
            let _ = handle.join();
        }
    }
}

impl Drop for Wave3ControlState {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Convert a kernel [`Errno`] into the negative POSIX wire error code expected by `rvisor-worker`.
#[inline]
pub(crate) const fn errno_code(errno: Errno) -> i32 {
    -errno.raw()
}

/// Truncate an error message to `max_bytes` on a UTF-8 character boundary.
pub(crate) fn truncate_error(msg: &str, max_bytes: usize) -> String {
    if msg.len() <= max_bytes {
        return msg.to_owned();
    }
    let suffix = "...";
    let mut end = max_bytes.saturating_sub(suffix.len());
    while end > 0 && !msg.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + suffix.len());
    out.push_str(&msg[..end]);
    out.push_str(suffix);
    out
}
