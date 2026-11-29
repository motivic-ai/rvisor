//! Centralized arm64-safe seqlock helpers.
//!
//! # Memory-ordering rationale (arm64 / C++11 memory model)
//!
//! A plain `Acquire` load of the closing sequence number does **not** prevent
//! earlier `Relaxed` data loads from reordering past it on weakly-ordered
//! architectures like arm64 (x86-64 hides this bug because of TSO). Likewise,
//! the writer's odd-sequence store must be followed by a `Release` fence before
//! any atomic data stores so readers observing any updated word are guaranteed
//! to observe the odd sequence (or later) at their closing check.
//!
//! Every data word read or written inside a seqlock section **must** be an
//! atomic (e.g. from an [`AtomicColumn`](crate::AtomicColumn)), accessed with
//! `Ordering::Relaxed`, so concurrent reads and writes never constitute a Rust
//! data race.

use core::sync::atomic::{AtomicU32, Ordering, fence};

use crate::plain::{AtomicRow, Plain};

/// Opaque even sequence stamp captured at the start of a lock-free seqlock read.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct SeqStamp(u32);

impl SeqStamp {
    /// Raw even sequence number.
    #[inline]
    pub const fn raw(self) -> u32 {
        self.0
    }
}

/// Centralized seqlock counter (`4` bytes, `#[repr(C)]`).
///
/// Even values mean quiescent / consistent; odd values mean a writer is active.
/// Writers must hold an external exclusive lock so at most one writer updates
/// a given [`SeqLock`] at a time.
#[repr(C)]
#[derive(Debug, Default)]
pub struct SeqLock {
    seq: AtomicU32,
}

const _: () = {
    assert!(core::mem::size_of::<SeqLock>() == 4);
    assert!(core::mem::align_of::<SeqLock>() == 4);
};

impl SeqLock {
    /// Create a new unlocked seqlock starting at sequence `0`.
    #[inline]
    pub const fn new() -> Self {
        Self {
            seq: AtomicU32::new(0),
        }
    }

    /// Try to begin a lock-free read section without spinning.
    ///
    /// Returns `None` if a writer is currently active (odd sequence).
    #[inline]
    pub fn try_read_begin(&self) -> Option<SeqStamp> {
        let s = self.seq.load(Ordering::Acquire);
        if (s & 1) != 0 {
            None
        } else {
            Some(SeqStamp(s))
        }
    }

    /// Spin until no writer is active and return the opening even [`SeqStamp`].
    #[inline]
    pub fn read_begin(&self) -> SeqStamp {
        loop {
            if let Some(stamp) = self.try_read_begin() {
                return stamp;
            }
            core::hint::spin_loop();
        }
    }

    /// Validate that no writer started since `stamp` was captured.
    ///
    /// Emits an explicit **`fence(Ordering::Acquire)`** before the closing
    /// sequence load so earlier `Relaxed` atomic data loads cannot reorder past
    /// the closing check on arm64.
    #[inline]
    pub fn read_validate(&self, stamp: SeqStamp) -> bool {
        fence(Ordering::Acquire);
        self.seq.load(Ordering::Relaxed) == stamp.0
    }

    /// Execute `f` (which must read only atomic data with `Relaxed` or stronger
    /// ordering) and retry until a consistent, untorn snapshot is observed.
    #[inline]
    pub fn read<T>(&self, mut f: impl FnMut() -> T) -> T {
        loop {
            let stamp = self.read_begin();
            let val = f();
            if self.read_validate(stamp) {
                return val;
            }
        }
    }

    /// Begin a writer section.
    ///
    /// Caller **must** hold the protecting exclusive lock so no other writer
    /// concurrently calls `write_begin` on this [`SeqLock`].
    ///
    /// Emits an explicit **`fence(Ordering::Release)`** after storing the odd
    /// sequence number so subsequent `Relaxed` atomic data writes cannot
    /// reorder before the odd-sequence announcement on arm64.
    #[inline]
    pub fn write_begin(&self) -> SeqWriteGuard<'_> {
        let cur = self.seq.load(Ordering::Relaxed);
        debug_assert!(
            (cur & 1) == 0,
            "SeqLock::write_begin called while already odd (missing exclusive lock)"
        );
        let odd = cur.wrapping_add(1);
        self.seq.store(odd, Ordering::Relaxed);
        fence(Ordering::Release);
        SeqWriteGuard {
            lock: self,
            even_next: odd.wrapping_add(1),
        }
    }

    /// Convenience helper running `f` inside a seqlock write section.
    ///
    /// Caller **must** hold the protecting exclusive lock.
    #[inline]
    pub fn write<R>(&self, f: impl FnOnce() -> R) -> R {
        let _guard = self.write_begin();
        f()
    }

    /// Current raw sequence value (for diagnostics / tests).
    #[inline]
    pub fn raw(&self) -> u32 {
        self.seq.load(Ordering::Relaxed)
    }
}

/// RAII guard for a seqlock write section. Publishes the closing even sequence
/// with `Ordering::Release` on drop.
pub struct SeqWriteGuard<'a> {
    lock: &'a SeqLock,
    even_next: u32,
}

impl Drop for SeqWriteGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        self.lock.seq.store(self.even_next, Ordering::Release);
    }
}

impl AtomicRow for SeqLock {
    const PLAIN_SIZE: usize = 4;
    // Never direct-mappable: `restore_bytes` must always clear the odd writer
    // bit (`& !1`) so a corrupt snapshot cannot cause infinite reader spin.
    const DIRECT_MAP_COMPATIBLE: bool = false;

    #[inline]
    fn new_zeroed() -> Self {
        Self::new()
    }

    #[inline]
    fn reset_atomic(&self) {
        self.seq.store(0, Ordering::Relaxed);
    }

    #[inline]
    fn snapshot_bytes(&self, dst: &mut [u8]) {
        self.seq.load(Ordering::Acquire).write_plain(dst);
    }

    #[inline]
    fn restore_bytes(&self, src: &[u8]) {
        // Restored seqlocks are always quiescent (even).
        let v = u32::read_plain(src) & !1;
        self.seq.store(v, Ordering::Relaxed);
    }
}
