//! Socket buffer implementations for Kill Criterion 4:
//! 1. `ExtentRingBuf`: 4 KiB CoW extent-backed ring buffer (models `rvisor-kernel-frames`
//!    zero-copy snapshot/fork via extent refcounts and lazy extent allocation).
//! 2. `ContiguousRingBuf`: caller-owned flat byte ring buffer (models `smoltcp::storage::RingBuffer`).
//! 3. `HeapChunkBuf`: heap chunked `VecDeque<Vec<u8>>` buffer (models heap-allocated socket queues).

use std::collections::VecDeque;
use std::sync::Arc;

/// Fixed extent granularity in rvisor (4 KiB).
pub const EXTENT_SIZE: usize = 4096;

/// Reference-counted 4 KiB extent page supporting safe Copy-on-Write via `Arc::make_mut`.
#[derive(Clone, Debug)]
pub struct ExtentPage(Arc<[u8; EXTENT_SIZE]>);

impl ExtentPage {
    pub fn new_zeroed() -> Self {
        Self(Arc::new([0u8; EXTENT_SIZE]))
    }

    #[inline]
    pub fn as_slice(&self) -> &[u8; EXTENT_SIZE] {
        &self.0
    }

    /// Returns a mutable reference to the 4 KiB page. If shared (`strong_count > 1`),
    /// performs copy-on-write and returns `true` for the `cow_copied` flag.
    #[inline]
    pub fn make_mut(&mut self) -> (&mut [u8; EXTENT_SIZE], bool) {
        let was_shared = Arc::strong_count(&self.0) > 1;
        let inner = Arc::make_mut(&mut self.0);
        (inner, was_shared)
    }

    #[inline]
    pub fn is_shared(&self) -> bool {
        Arc::strong_count(&self.0) > 1
    }
}

/// Snapshot of an `ExtentRingBuf` — holds only extent handles (zero byte copies!).
#[derive(Clone, Debug)]
pub struct ExtentRingSnapshot {
    pub capacity: usize,
    pub head_offset: usize,
    pub len: usize,
    pub extents: Vec<ExtentPage>,
}

/// 4 KiB extent-backed circular socket buffer with lazy extent allocation and zero-copy CoW snapshot.
#[derive(Clone, Debug)]
pub struct ExtentRingBuf {
    capacity: usize,
    /// Byte offset inside the front extent where readable data begins (`0..EXTENT_SIZE`).
    head_offset: usize,
    /// Total readable bytes currently buffered.
    len: usize,
    /// Ordered ring of resident 4 KiB extents holding `[head_offset .. head_offset + len)`.
    extents: VecDeque<ExtentPage>,
    /// Reusable local free-list of unshared 4 KiB extents (avoids allocator churn on steady state).
    free_extents: Vec<ExtentPage>,
    /// Total CoW page copies triggered on write after snapshot/fork.
    cow_copies: u64,
}

impl ExtentRingBuf {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            head_offset: 0,
            len: 0,
            extents: VecDeque::new(),
            free_extents: Vec::new(),
            cow_copies: 0,
        }
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub fn available(&self) -> usize {
        self.capacity.saturating_sub(self.len)
    }

    #[inline]
    pub fn resident_extents(&self) -> usize {
        self.extents.len()
    }

    #[inline]
    pub fn cow_copies(&self) -> u64 {
        self.cow_copies
    }

    /// Approximate heap bytes currently backing this buffer (0 bytes when empty & no cached extents).
    pub fn resident_bytes(&self) -> usize {
        (self.extents.len() + self.free_extents.len()) * EXTENT_SIZE
    }

    #[inline]
    fn alloc_extent(&mut self) -> ExtentPage {
        while let Some(page) = self.free_extents.pop() {
            if !page.is_shared() {
                return page;
            }
        }
        ExtentPage::new_zeroed()
    }

    /// Append bytes to the tail of the extent ring, returning how many bytes were written.
    pub fn write(&mut self, data: &[u8]) -> usize {
        let to_write = data.len().min(self.available());
        if to_write == 0 {
            return 0;
        }
        let mut src_pos = 0usize;
        while src_pos < to_write {
            let tail_abs = self.head_offset + self.len;
            let ext_idx = tail_abs / EXTENT_SIZE;
            let ext_off = tail_abs % EXTENT_SIZE;
            if ext_idx >= self.extents.len() {
                let page = self.alloc_extent();
                self.extents.push_back(page);
            }
            let room = EXTENT_SIZE - ext_off;
            let chunk = (to_write - src_pos).min(room);
            let page = &mut self.extents[ext_idx];
            let (buf, copied) = page.make_mut();
            if copied {
                self.cow_copies += 1;
            }
            buf[ext_off..ext_off + chunk].copy_from_slice(&data[src_pos..src_pos + chunk]);
            self.len += chunk;
            src_pos += chunk;
        }
        to_write
    }

    /// Read bytes from the front of the extent ring into `dst`, releasing fully consumed extents.
    pub fn read(&mut self, dst: &mut [u8]) -> usize {
        let to_read = dst.len().min(self.len);
        if to_read == 0 {
            return 0;
        }
        let mut dst_pos = 0usize;
        while dst_pos < to_read {
            let page = &self.extents[0];
            let avail = (EXTENT_SIZE - self.head_offset).min(to_read - dst_pos);
            dst[dst_pos..dst_pos + avail]
                .copy_from_slice(&page.as_slice()[self.head_offset..self.head_offset + avail]);
            self.head_offset += avail;
            self.len -= avail;
            dst_pos += avail;
            if self.head_offset == EXTENT_SIZE || self.len == 0 {
                if let Some(old) = self.extents.pop_front()
                    && !old.is_shared()
                    && self.free_extents.len() < 16
                {
                    self.free_extents.push(old);
                }
                self.head_offset = 0;
            }
        }
        to_read
    }

    /// Peek up to `max_len` bytes starting at `offset` from head into `out` (used by TCP TX).
    pub fn peek_at(&self, offset: usize, max_len: usize, out: &mut Vec<u8>) -> usize {
        out.clear();
        if offset >= self.len || max_len == 0 {
            return 0;
        }
        let avail = (self.len - offset).min(max_len);
        out.reserve(avail);
        let mut rem = avail;
        let mut abs = self.head_offset + offset;
        while rem > 0 {
            let ext_idx = abs / EXTENT_SIZE;
            let ext_off = abs % EXTENT_SIZE;
            let chunk = (EXTENT_SIZE - ext_off).min(rem);
            out.extend_from_slice(&self.extents[ext_idx].as_slice()[ext_off..ext_off + chunk]);
            abs += chunk;
            rem -= chunk;
        }
        avail
    }

    /// Consume `count` acknowledged bytes from the front (used by TCP `snd_una` advance).
    pub fn consume(&mut self, count: usize) -> usize {
        let mut rem = count.min(self.len);
        let consumed = rem;
        while rem > 0 {
            let step = (EXTENT_SIZE - self.head_offset).min(rem);
            self.head_offset += step;
            self.len -= step;
            rem -= step;
            if self.head_offset == EXTENT_SIZE || self.len == 0 {
                if let Some(old) = self.extents.pop_front()
                    && !old.is_shared()
                    && self.free_extents.len() < 16
                {
                    self.free_extents.push(old);
                }
                self.head_offset = 0;
            }
        }
        consumed
    }

    /// Overwrite `bytes_to_touch` bytes starting at head (measures post-fork CoW fault cost).
    pub fn overwrite_in_place(&mut self, bytes_to_touch: usize, fill: u8) -> usize {
        let target = bytes_to_touch.min(self.len);
        let mut done = 0usize;
        let mut abs = self.head_offset;
        while done < target {
            let ext_idx = abs / EXTENT_SIZE;
            let ext_off = abs % EXTENT_SIZE;
            let chunk = (EXTENT_SIZE - ext_off).min(target - done);
            let (buf, copied) = self.extents[ext_idx].make_mut();
            if copied {
                self.cow_copies += 1;
            }
            buf[ext_off..ext_off + chunk].fill(fill);
            abs += chunk;
            done += chunk;
        }
        done
    }

    /// Zero-copy CoW snapshot: clones only the `Arc` extent references, never copying 4 KiB bytes!
    pub fn snapshot_cow(&self) -> ExtentRingSnapshot {
        ExtentRingSnapshot {
            capacity: self.capacity,
            head_offset: self.head_offset,
            len: self.len,
            extents: self.extents.iter().cloned().collect(),
        }
    }
}

/// Contiguous byte ring buffer (mirrors `smoltcp::storage::RingBuffer<u8>`).
#[derive(Clone, Debug)]
pub struct ContiguousRingBuf {
    storage: Vec<u8>,
    read_at: usize,
    length: usize,
}

impl ContiguousRingBuf {
    pub fn new(capacity: usize) -> Self {
        Self {
            storage: vec![0u8; capacity],
            read_at: 0,
            length: 0,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.length
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        self.storage.len()
    }

    pub fn write(&mut self, data: &[u8]) -> usize {
        let cap = self.storage.len();
        let to_write = data.len().min(cap - self.length);
        if to_write == 0 {
            return 0;
        }
        let write_at = (self.read_at + self.length) % cap;
        let first = to_write.min(cap - write_at);
        self.storage[write_at..write_at + first].copy_from_slice(&data[..first]);
        if first < to_write {
            self.storage[..to_write - first].copy_from_slice(&data[first..to_write]);
        }
        self.length += to_write;
        to_write
    }

    pub fn read(&mut self, dst: &mut [u8]) -> usize {
        let cap = self.storage.len();
        let to_read = dst.len().min(self.length);
        if to_read == 0 {
            return 0;
        }
        let first = to_read.min(cap - self.read_at);
        dst[..first].copy_from_slice(&self.storage[self.read_at..self.read_at + first]);
        if first < to_read {
            dst[first..to_read].copy_from_slice(&self.storage[..to_read - first]);
        }
        self.read_at = (self.read_at + to_read) % cap;
        self.length -= to_read;
        to_read
    }

    /// Snapshot copying only the occupied logical bytes (`smoltcp` minimum export cost).
    pub fn snapshot_occupied(&self) -> Vec<u8> {
        let cap = self.storage.len();
        let mut out = vec![0u8; self.length];
        if self.length == 0 {
            return out;
        }
        let first = self.length.min(cap - self.read_at);
        out[..first].copy_from_slice(&self.storage[self.read_at..self.read_at + first]);
        if first < self.length {
            out[first..].copy_from_slice(&self.storage[..self.length - first]);
        }
        out
    }

    /// Snapshot cloning the full caller-owned backing allocation.
    pub fn snapshot_full(&self) -> Vec<u8> {
        self.storage.clone()
    }
}

/// Heap-chunked queue buffer (models heap-allocated segment/chunk queues).
#[derive(Clone, Debug)]
pub struct HeapChunkBuf {
    capacity: usize,
    len: usize,
    chunks: VecDeque<(Vec<u8>, usize)>,
}

impl HeapChunkBuf {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            len: 0,
            chunks: VecDeque::new(),
        }
    }

    pub fn write(&mut self, data: &[u8]) -> usize {
        let to_write = data.len().min(self.capacity - self.len);
        if to_write == 0 {
            return 0;
        }
        self.chunks.push_back((data[..to_write].to_vec(), 0));
        self.len += to_write;
        to_write
    }

    pub fn read(&mut self, dst: &mut [u8]) -> usize {
        let to_read = dst.len().min(self.len);
        let mut pos = 0;
        while pos < to_read {
            let (buf, off) = self.chunks.front_mut().expect("len > 0");
            let avail = (buf.len() - *off).min(to_read - pos);
            dst[pos..pos + avail].copy_from_slice(&buf[*off..*off + avail]);
            *off += avail;
            pos += avail;
            self.len -= avail;
            if *off == buf.len() {
                self.chunks.pop_front();
            }
        }
        to_read
    }

    /// Deep-copy snapshot of all buffered heap chunks.
    pub fn snapshot_deep(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.len);
        for (buf, off) in &self.chunks {
            out.extend_from_slice(&buf[*off..]);
        }
        out
    }
}
