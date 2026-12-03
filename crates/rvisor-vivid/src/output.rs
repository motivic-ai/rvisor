//! Bounded, thread-safe capture buffer for guest console and serial output.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

/// Default per-console captured output buffer capacity (256 KiB).
pub const DEFAULT_OUTPUT_CAPACITY: usize = 256 * 1024;

pub(crate) fn lock_unpoison<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

struct OutputState {
    buf: VecDeque<u8>,
    cap: usize,
    total_written: u64,
    closed: bool,
}

impl OutputState {
    fn new(cap: usize) -> Self {
        Self {
            buf: VecDeque::new(),
            cap,
            total_written: 0,
            closed: false,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.total_written = self.total_written.saturating_add(bytes.len() as u64);
        if bytes.len() >= self.cap {
            self.buf.clear();
            let start = bytes.len() - self.cap;
            if let Some(tail) = bytes.get(start..) {
                self.buf.extend(tail);
            }
            return;
        }
        let overflow = self
            .buf
            .len()
            .saturating_add(bytes.len())
            .saturating_sub(self.cap);
        if overflow > 0 {
            self.buf.drain(..overflow);
        }
        self.buf.extend(bytes);
    }

    fn contains(&mut self, needle: &[u8]) -> bool {
        if needle.is_empty() {
            return true;
        }
        let slice = self.buf.make_contiguous();
        slice.windows(needle.len()).any(|w| w == needle)
    }

    /// A line that has ended and whose first byte is still retained.
    fn has_line(&mut self, line: &[u8]) -> bool {
        let first_is_whole = self.total_written == self.buf.len() as u64;
        let mut lines = self.buf.make_contiguous().split(|&b| b == b'\n');
        lines.next_back();
        lines
            .enumerate()
            .any(|(i, l)| (i > 0 || first_is_whole) && l.strip_suffix(b"\r").unwrap_or(l) == line)
    }
}

/// Bounded, thread-safe capture buffer for bytes written by a guest console.
#[derive(Clone)]
pub struct ConsoleOutput {
    inner: Arc<(Mutex<OutputState>, Condvar)>,
}

impl ConsoleOutput {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            inner: Arc::new((Mutex::new(OutputState::new(capacity)), Condvar::new())),
        }
    }

    pub(crate) fn push(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let (lock, cv) = &*self.inner;
        let mut state = lock_unpoison(lock);
        state.push(bytes);
        cv.notify_all();
    }

    pub(crate) fn notify_closed(&self) {
        let (lock, cv) = &*self.inner;
        let mut state = lock_unpoison(lock);
        state.closed = true;
        cv.notify_all();
    }

    /// Waits until `needle` appears in the captured output or `deadline` passes (or the machine
    /// finishes without producing it). Returns `true` if `needle` was observed.
    pub fn wait_for(&self, needle: &[u8], deadline: Instant) -> bool {
        self.wait(deadline, |state| state.contains(needle))
    }

    /// Like [`Self::wait_for`], for a whole line ended by `\n` or `\r\n`: text that only
    /// quotes the line, such as the kernel's echo of its command line, does not count.
    pub fn wait_for_line(&self, line: &[u8], deadline: Instant) -> bool {
        self.wait(deadline, |state| state.has_line(line))
    }

    fn wait(&self, deadline: Instant, mut seen: impl FnMut(&mut OutputState) -> bool) -> bool {
        let (lock, cv) = &*self.inner;
        let mut state = lock_unpoison(lock);
        loop {
            if seen(&mut state) {
                return true;
            }
            if state.closed {
                return false;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let remaining = deadline.saturating_duration_since(now);
            let (guard, timeout) = cv
                .wait_timeout(state, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            state = guard;
            if timeout.timed_out() {
                return seen(&mut state);
            }
        }
    }

    /// Returns a copy of the bytes currently retained in the bounded buffer.
    pub fn snapshot(&self) -> Vec<u8> {
        let (lock, _) = &*self.inner;
        let mut state = lock_unpoison(lock);
        state.buf.make_contiguous().to_vec()
    }

    /// Returns the total number of bytes received since machine creation, including any evicted
    /// older bytes once capacity was reached.
    pub fn total_written(&self) -> u64 {
        let (lock, _) = &*self.inner;
        lock_unpoison(lock).total_written
    }

    /// Returns the maximum number of bytes retained by this buffer.
    pub fn capacity(&self) -> usize {
        let (lock, _) = &*self.inner;
        lock_unpoison(lock).cap
    }
}

#[cfg(test)]
mod tests {
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    use super::*;

    struct JoinOnDrop<T = ()>(Option<JoinHandle<T>>);

    impl<T> Drop for JoinOnDrop<T> {
        fn drop(&mut self) {
            if let Some(h) = self.0.take() {
                let _ = h.join();
            }
        }
    }

    #[test]
    fn console_output_is_bounded_and_wakes_waiter() {
        let out = ConsoleOutput::new(16);
        assert_eq!(out.capacity(), 16);

        let writer = out.clone();
        let handle = thread::spawn(move || {
            thread::sleep(Duration::from_millis(15));
            writer.push(b"0123456789");
            writer.push(b"abcdefghijREADY");
        });
        let _guard = JoinOnDrop(Some(handle));

        assert!(out.wait_for(b"READY", Instant::now() + Duration::from_secs(5)));
        let snap = out.snapshot();
        assert_eq!(snap.len(), 16);
        assert_eq!(&snap, b"9abcdefghijREADY");
        assert_eq!(out.total_written(), 25);

        out.notify_closed();
        assert!(!out.wait_for(b"MISSING", Instant::now() + Duration::from_secs(5)));
        assert!(out.wait_for(b"READY", Instant::now() + Duration::from_secs(5)));
    }

    #[test]
    fn a_line_is_matched_whole_and_only_once_it_has_ended() {
        let seen = |out: &ConsoleOutput| out.wait_for_line(b"serving", Instant::now());
        let out = ConsoleOutput::new(64);
        out.push(b"x=serving\r\n    serving\r\nserving");
        assert!(!seen(&out));
        out.push(b"2\r\nserving\r");
        assert!(!seen(&out));
        out.push(b"\n");
        assert!(seen(&out));

        let first = ConsoleOutput::new(64);
        first.push(b"serving\n");
        assert!(seen(&first));

        let cut = ConsoleOutput::new(8);
        cut.push(b"not serving\n");
        assert_eq!(cut.snapshot(), b"serving\n");
        assert!(!seen(&cut));
    }
}
