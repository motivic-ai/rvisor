//! POSIX anonymous pipes (`pipe2`, `F_GETPIPE_SZ`, `F_SETPIPE_SZ`) backed by a
//! circular byte buffer locked at [`rvisor_kernel_core::LockLevel::PipeOrSocket`] (120).
//!
//! # Lock Order & Deferred Wakeups
//! - Pipe buffer mutations hold `LockLevel::PipeOrSocket` (120) and notify
//!   `WaitTable` queues at `LockLevel::WaitQueue` (150) (`120 < 150`).
//! - Epoll notifications are NEVER invoked under `PipeOrSocket` or `WaitQueue`;
//!   they are appended onto a `DeferredList` and drained strictly after dropping
//!   `PipeOrSocket` (`held_lock_count() == 0`).

mod buffer;
mod pipe_obj;
mod store;
#[cfg(test)]
mod tests;

use rvisor_kernel_core::kind::{WaitEntry, WaitQueue};
use rvisor_kernel_table::{Handle, RegisteredThread};
use rvisor_kernel_task::TaskTables;

pub use pipe_obj::Pipe;
pub use store::PipeStore;

/// Guaranteed atomic write threshold for POSIX pipes (`PIPE_BUF`).
pub const PIPE_BUF: usize = 4096;

/// Default circular buffer capacity (64 KiB, matching Linux default 16 × 4 KiB pages).
pub const DEFAULT_PIPE_CAPACITY: usize = 64 * 1024;

/// Minimum pipe capacity (`4 KiB`, one page; ensures `capacity >= PIPE_BUF`).
pub const MIN_PIPE_CAPACITY: usize = 4096;

/// Maximum pipe capacity (`1 MiB`, matching Linux default `fs.pipe-max-size`).
pub const MAX_PIPE_CAPACITY: usize = 1024 * 1024;

/// `fcntl(2)` command: set pipe capacity (`F_SETPIPE_SZ`).
pub const F_SETPIPE_SZ: i32 = 1031;

/// `fcntl(2)` command: get pipe capacity (`F_GETPIPE_SZ`).
pub const F_GETPIPE_SZ: i32 = 1032;

/// `FileDescMeta::backend_aux` tag identifying the read end of a pipe.
pub const PIPE_END_READ: u64 = 0;

/// `FileDescMeta::backend_aux` tag identifying the write end of a pipe.
pub const PIPE_END_WRITE: u64 = 1;

/// `FileDescMeta::backend_aux` tag for a FIFO opened `O_RDWR`: both ends at once.
pub const PIPE_END_BOTH: u64 = 2;

/// The end tag's bits of `backend_aux`. A FIFO read end opened `O_NONBLOCK` before any
/// writer keeps `(w_counter + 1) << 2` above them: no `POLLHUP` until a writer has come
/// (Linux `f_version`).
pub(super) const PIPE_END_MASK: u64 = 3;

#[inline]
pub(super) fn reads(aux: u64) -> bool {
    aux & PIPE_END_MASK != PIPE_END_WRITE
}

#[inline]
pub(super) fn writes(aux: u64) -> bool {
    aux & PIPE_END_MASK != PIPE_END_READ
}

/// A FIFO's identity: `(filesystem id, inode number)`.
pub type FifoKey = (u64, u64);

/// Result of [`PipeStore::fifo_open`]: the FIFO's pipe, the description's `backend_aux`,
/// and, for a blocking open that found no partner, the partner's open counter to wait on.
#[derive(Copy, Clone, Debug)]
pub struct FifoOpen {
    pub pipe_id: u64,
    pub backend_aux: u64,
    pub wait_for_partner: Option<u64>,
}

/// Panic-safe wait-queue detach guard ensuring zero leaked [`WaitEntry`] rows on
/// normal return or unwind without holding an immutable `&RegisteredThread` borrow
/// across `&mut RegisteredThread` wait calls.
pub(crate) struct TaskWaitGuard<'a> {
    tasks: &'a TaskTables,
    queue: Handle<WaitQueue>,
    entry: Handle<WaitEntry>,
    active: bool,
}

impl<'a> TaskWaitGuard<'a> {
    pub(crate) fn new(
        tasks: &'a TaskTables,
        queue: Handle<WaitQueue>,
        entry: Handle<WaitEntry>,
    ) -> Self {
        Self {
            tasks,
            queue,
            entry,
            active: true,
        }
    }

    pub(crate) fn detach(mut self, thread: &RegisteredThread) {
        if self.active {
            self.active = false;
            let _ = self
                .tasks
                .wait_table()
                .detach(self.queue, self.entry, thread);
        }
    }
}

impl Drop for TaskWaitGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            self.active = false;
            let tmp = self.tasks.quiescence().register();
            let _ = self.tasks.wait_table().detach(self.queue, self.entry, &tmp);
        }
    }
}

/// Internal snapshot view of a live [`Pipe`].
pub(crate) struct PipeSnapshotState {
    pub capacity: usize,
    pub data: Vec<u8>,
    pub fifo_key: Option<FifoKey>,
    pub r_counter: u64,
    pub w_counter: u64,
}
