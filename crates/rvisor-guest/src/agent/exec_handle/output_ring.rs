//! Bounded byte ring buffer with monotonic stream offsets for managed exec stdout/stderr.

use std::collections::VecDeque;

use rvisor_protocol::{MAX_EXEC_BUFFER_BYTES, MAX_EXEC_OUTPUT_BYTES};

/// Minimum per-stream retained output ring buffer size (4 KiB).
pub(crate) const MIN_OUTPUT_BUFFER_BYTES: usize = 4 * 1024;

/// Maximum per-stream retained output ring buffer size (16 MiB).
pub(crate) const MAX_OUTPUT_BUFFER_BYTES: usize = MAX_EXEC_BUFFER_BYTES as usize;

/// Clamp a wire `max_output_buffer_bytes` value to `4 KiB..=16 MiB` (`0` selects the default).
pub(crate) fn clamp_buffer_bytes(requested: u32) -> usize {
    if requested == 0 {
        MAX_EXEC_OUTPUT_BYTES
    } else {
        (requested as usize).clamp(MIN_OUTPUT_BUFFER_BYTES, MAX_OUTPUT_BUFFER_BYTES)
    }
}

/// Bounded byte ring buffer tracking monotonic stream byte offsets.
///
/// Oldest bytes are evicted when new writes exceed `capacity`, advancing
/// `base_offset` so callers can detect truncation and read incrementally by offset.
#[derive(Debug)]
pub(crate) struct OutputRing {
    buf: VecDeque<u8>,
    capacity: usize,
    total_written: u64,
    base_offset: u64,
}

impl OutputRing {
    /// Create a new empty ring retaining at most `capacity` bytes.
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            buf: VecDeque::new(),
            capacity,
            total_written: 0,
            base_offset: 0,
        }
    }

    /// Total monotonic bytes written into this stream since creation.
    pub(crate) fn total_written(&self) -> u64 {
        self.total_written
    }

    /// Earliest byte offset still retained in the ring (`total_written - len`).
    pub(crate) fn base_offset(&self) -> u64 {
        self.base_offset
    }

    /// Append `data` to the ring, evicting oldest bytes to stay within `capacity`.
    ///
    /// Returns the monotonic starting offset assigned to `data`.
    pub(crate) fn push(&mut self, data: &[u8]) -> u64 {
        let start_offset = self.total_written;
        if data.is_empty() {
            return start_offset;
        }
        self.total_written = self.total_written.saturating_add(data.len() as u64);
        if self.capacity == 0 {
            self.buf.clear();
            self.base_offset = self.total_written;
            return start_offset;
        }
        if data.len() >= self.capacity {
            let tail_start = data.len() - self.capacity;
            self.buf.clear();
            self.buf.extend(&data[tail_start..]);
            self.base_offset = self.total_written - self.buf.len() as u64;
            return start_offset;
        }
        let overflow = (self.buf.len() + data.len()).saturating_sub(self.capacity);
        if overflow > 0 {
            self.buf.drain(..overflow);
        }
        self.buf.extend(data);
        self.base_offset = self.total_written - self.buf.len() as u64;
        start_offset
    }

    /// Read up to `max_bytes` starting from `offset`.
    ///
    /// Returns `(actual_start_offset, bytes, next_offset)` where:
    /// - If `offset >= total_written`, returns `(offset, Vec::new(), offset)`.
    /// - Otherwise `actual_start_offset = offset.max(base_offset)` and
    ///   `next_offset = actual_start_offset + bytes.len() as u64`.
    pub(crate) fn read_from(&self, offset: u64, max_bytes: usize) -> (u64, Vec<u8>, u64) {
        if offset >= self.total_written {
            return (offset, Vec::new(), offset);
        }
        let actual_start = offset.max(self.base_offset);
        if max_bytes == 0 {
            return (actual_start, Vec::new(), actual_start);
        }
        let rel_start = (actual_start - self.base_offset) as usize;
        let available = self.buf.len().saturating_sub(rel_start);
        let to_copy = available.min(max_bytes);
        let mut out = Vec::with_capacity(to_copy);
        let (front, back) = self.buf.as_slices();
        if rel_start < front.len() {
            let first = (front.len() - rel_start).min(to_copy);
            out.extend_from_slice(&front[rel_start..rel_start + first]);
            let rem = to_copy - first;
            if rem > 0 {
                out.extend_from_slice(&back[..rem]);
            }
        } else {
            let back_start = rel_start - front.len();
            out.extend_from_slice(&back[back_start..back_start + to_copy]);
        }
        let next_offset = actual_start + out.len() as u64;
        (actual_start, out, next_offset)
    }
}

#[cfg(test)]
#[path = "output_ring_test.rs"]
mod tests;
