//! Guest-driven application readiness attribute (`/run/rvisor/ready`, `0o666`).

use core::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_fs::{AttrContext, AttrOps, AttrReadMode};

/// Sink notified once when the guest first declares readiness via `/run/rvisor/ready`.
///
/// Runs synchronously on the guest write syscall path outside internal locks;
/// implementations must only flip state or perform a non-blocking wake.
pub trait GuestReadySink: Send + Sync {
    /// Invoked once when readiness transitions from `false` to `true`.
    fn on_ready(&self);
}

/// Shared state backing `/run/rvisor/ready`.
pub(crate) struct ReadyState {
    ready: AtomicBool,
    sink: Mutex<Option<Arc<dyn GuestReadySink>>>,
}

impl ReadyState {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            ready: AtomicBool::new(false),
            sink: Mutex::new(None),
        })
    }

    #[inline]
    pub(crate) fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    /// Sticky, idempotent transition to ready; notifies any sink outside locks.
    pub(crate) fn mark_ready(&self) -> bool {
        if self.ready.swap(true, Ordering::AcqRel) {
            return false;
        }
        let sink = self.sink.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(sink) = sink {
            sink.on_ready();
        }
        true
    }

    pub(crate) fn restore(&self, ready: bool) {
        self.ready.store(ready, Ordering::Release);
    }

    /// Install or clear the readiness sink; returns whether readiness was already declared.
    /// A write racing the install can both make this return `true` and call the sink.
    pub(crate) fn set_sink(&self, sink: Option<Arc<dyn GuestReadySink>>) -> bool {
        let previous = {
            let mut guard = self.sink.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::replace(&mut *guard, sink)
        };
        drop(previous);
        self.ready.load(Ordering::Acquire)
    }
}

/// `AttrOps` implementation for `/run/rvisor/ready` (`0o666`).
pub(crate) struct ReadyAttr {
    state: Arc<ReadyState>,
}

impl ReadyAttr {
    pub(crate) fn new(state: Arc<ReadyState>) -> Arc<Self> {
        Arc::new(Self { state })
    }
}

impl AttrOps for ReadyAttr {
    fn mode(&self) -> u32 {
        0o666
    }

    fn read_mode(&self) -> AttrReadMode {
        AttrReadMode::FreshOnOffsetZero
    }

    fn show(&self, _ctx: &AttrContext, out: &mut Vec<u8>) -> Result<(), Errno> {
        out.extend_from_slice(if self.state.is_ready() {
            b"1\n"
        } else {
            b"0\n"
        });
        Ok(())
    }

    fn store(&self, _ctx: &AttrContext, data: &[u8]) -> Result<usize, Errno> {
        if data != b"1" && data != b"1\n" {
            return Err(Errno::EINVAL);
        }
        self.state.mark_ready();
        Ok(data.len())
    }
}
