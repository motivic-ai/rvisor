//! Fixed-capacity circular byte buffer for pipes with optional `O_DIRECT` packet boundaries.

use std::collections::VecDeque;

use rvisor_kernel_abi::errno::Errno;

use super::PIPE_BUF;

/// Fixed-capacity circular byte buffer supporting O(1) read/write, resizing,
/// and optional `O_DIRECT` packet boundaries.
pub(super) struct PipeRing {
    pub(super) buf: Vec<u8>,
    pub(super) head: usize,
    len: usize,
    /// Chunk boundaries queued when `O_DIRECT` packets are present: `(len, is_packet)`.
    /// Empty in pure streaming mode for zero overhead.
    packets: VecDeque<(usize, bool)>,
}

impl PipeRing {
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            buf: vec![0u8; capacity],
            head: 0,
            len: 0,
            packets: VecDeque::new(),
        }
    }

    #[inline]
    pub(super) fn capacity(&self) -> usize {
        self.buf.len()
    }

    #[inline]
    pub(super) fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub(super) fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub(super) fn is_full(&self) -> bool {
        self.len == self.buf.len()
    }

    #[inline]
    pub(super) fn free_space(&self) -> usize {
        self.buf.len() - self.len
    }

    pub(super) fn peek_into(&self, dst: &mut [u8]) -> usize {
        let n = self.len.min(dst.len());
        if n == 0 {
            return 0;
        }
        let cap = self.buf.len();
        let first = (cap - self.head).min(n);
        dst[..first].copy_from_slice(&self.buf[self.head..self.head + first]);
        let second = n - first;
        if second > 0 {
            dst[first..n].copy_from_slice(&self.buf[..second]);
        }
        n
    }

    fn discard(&mut self, count: usize) {
        let n = self.len.min(count);
        if n == 0 {
            return;
        }
        let cap = self.buf.len();
        self.head = (self.head + n) % cap;
        self.len -= n;
        if self.len == 0 {
            self.head = 0;
        }
    }

    pub(super) fn read_into(&mut self, dst: &mut [u8]) -> usize {
        if let Some(&(chunk_len, is_packet)) = self.packets.front() {
            let avail = chunk_len.min(self.len);
            if is_packet {
                self.packets.pop_front();
                let copied = avail.min(dst.len());
                if copied > 0 {
                    self.peek_into(&mut dst[..copied]);
                }
                self.discard(avail);
                return copied;
            }
            let copied = avail.min(dst.len());
            if copied > 0 {
                self.peek_into(&mut dst[..copied]);
                self.discard(copied);
            }
            if copied >= chunk_len || self.len == 0 {
                self.packets.pop_front();
            } else if let Some((front_len, _)) = self.packets.front_mut() {
                *front_len -= copied;
            }
            return copied;
        }
        let n = self.peek_into(dst);
        self.discard(n);
        n
    }

    fn write_raw(&mut self, src: &[u8]) -> usize {
        let n = self.free_space().min(src.len());
        if n == 0 {
            return 0;
        }
        let cap = self.buf.len();
        let tail = (self.head + self.len) % cap;
        let first = (cap - tail).min(n);
        self.buf[tail..tail + first].copy_from_slice(&src[..first]);
        let second = n - first;
        if second > 0 {
            self.buf[..second].copy_from_slice(&src[first..n]);
        }
        self.len += n;
        n
    }

    pub(super) fn write_from(&mut self, src: &[u8]) -> usize {
        let n = self.write_raw(src);
        if n > 0 && !self.packets.is_empty() {
            if let Some((last_len, false)) = self.packets.back_mut() {
                *last_len += n;
            } else {
                self.packets.push_back((n, false));
            }
        }
        n
    }

    pub(super) fn write_from_direct(&mut self, src: &[u8]) -> usize {
        let mut total = 0usize;
        while total < src.len() && self.free_space() > 0 {
            let chunk_len = (src.len() - total).min(PIPE_BUF).min(self.free_space());
            if self.packets.is_empty() && self.len > 0 {
                self.packets.push_back((self.len, false));
            }
            let written = self.write_raw(&src[total..total + chunk_len]);
            if written == 0 {
                break;
            }
            self.packets.push_back((written, true));
            total += written;
        }
        total
    }

    pub(super) fn resize(&mut self, new_cap: usize) -> Result<(), Errno> {
        if new_cap < self.len {
            return Err(Errno::EBUSY);
        }
        if new_cap == self.buf.len() {
            return Ok(());
        }
        let mut next = vec![0u8; new_cap];
        if self.len > 0 {
            let cap = self.buf.len();
            let first = (cap - self.head).min(self.len);
            next[..first].copy_from_slice(&self.buf[self.head..self.head + first]);
            let second = self.len - first;
            if second > 0 {
                next[first..self.len].copy_from_slice(&self.buf[..second]);
            }
        }
        self.buf = next;
        self.head = 0;
        Ok(())
    }
}
