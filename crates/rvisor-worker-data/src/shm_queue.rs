//! Direct shared-memory single-reader Queue fast path (`LocalShmQueue*`) and competing
//! multi-reader broker mode (`LocalMultiReaderQueue`).
//!
//! # Single-Reader Direct Fast Path
//!
//! When a queue has a single reader on the same worker, there are no competing consumers and no
//! visibility leases to broker. [`LocalShmQueueProducer`] / [`LocalShmQueueMultiProducer`] and
//! [`LocalShmQueueConsumer`] wrap `rvisor_ring::ShmRing` / `MultiProducer` / `RingConsumer`
//! directly with zero intermediate daemon copy:
//! - Single messages use a 1-byte tag (`0x00`) in a reusable scratch buffer (or direct zero-copy
//!   raw pass-through via [`LocalShmQueueProducer::try_push_raw`] when single-only).
//! - Batched sends (`push_batch` / `push_batch_blocking`) pack `N` messages into a single
//!   `rvisor-ring` frame (`[0x01][count: u32 LE][len_0: u32 LE][bytes_0]...`) up to `max_msg_len`,
//!   amortizing atomic index updates and cache-line handoffs across the entire batch while
//!   inheriting `rvisor-ring`'s adaptive spin + `eventfd` sleep.
//!
//! # Competing Multi-Reader Broker Mode
//!
//! [`LocalMultiReaderQueue`] provides competing-consumer semantics (monotonic delivery IDs,
//! visibility timeouts with O(1) amortized expiry check via min-heap, `ack`, and `nack`) so
//! multi-reader queues run locally without network hops and can be benchmarked directly against
//! single-reader `ShmRing` on the same machine.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, VecDeque};
use std::os::fd::{BorrowedFd, OwnedFd, RawFd};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use rvisor_ring::{MultiProducer, RingConfig, RingConsumer, RingError, RingProducer, ShmRing};

use crate::error::WorkerDataError;
use crate::proto::{
    DEFAULT_DATA_MAX_MSG_LEN, DEFAULT_DATA_RING_CAPACITY, DEFAULT_DATA_SPIN_ITERS, MAX_BATCH_ITEMS,
    QueueDelivery,
};

/// Tag byte identifying a single unbatched message frame (`[0x00][payload...]`).
const TAG_SINGLE: u8 = 0x00;

/// Tag byte identifying a packed batch frame (`[0x01][count: u32 LE]([len: u32 LE][payload])...`).
const TAG_BATCH: u8 = 0x01;

/// Fixed header overhead of a packed batch frame (`tag: u8 + count: u32`).
const BATCH_HEADER_LEN: usize = 5;

/// Default [`RingConfig`] for direct shared-memory single-reader queues (1 MiB ring, 512 KiB max
/// frame, adaptive spin).
pub fn default_shm_queue_ring_config() -> RingConfig {
    RingConfig::new(DEFAULT_DATA_RING_CAPACITY, DEFAULT_DATA_MAX_MSG_LEN)
        .expect("default shm queue ring constants are valid")
        .with_spin_iters(DEFAULT_DATA_SPIN_ITERS)
}

/// Create a paired direct shared-memory single-reader queue (`(producer, consumer)`) over a fresh
/// sealed `rvisor_ring::ShmRing`.
pub fn create_local_shm_queue(
    cfg: RingConfig,
) -> Result<(LocalShmQueueProducer, LocalShmQueueConsumer), WorkerDataError> {
    let (prod, cons) = ShmRing::create_pair(cfg)?;
    Ok((
        LocalShmQueueProducer::from_producer(prod),
        LocalShmQueueConsumer::from_consumer(cons),
    ))
}

/// Exclusive single-producer endpoint for a same-worker direct shared-memory Queue.
///
/// Wraps [`rvisor_ring::RingProducer`] with a reusable packing scratch buffer so neither single
/// sends nor packed batch sends allocate on the hot path.
#[derive(Debug)]
pub struct LocalShmQueueProducer {
    producer: RingProducer,
    tx_buf: Vec<u8>,
}

impl LocalShmQueueProducer {
    /// Wrap an existing [`rvisor_ring::RingProducer`].
    pub fn from_producer(producer: RingProducer) -> Self {
        let prealloc = (producer.max_msg_len() as usize).min(64 * 1024);
        Self {
            producer,
            tx_buf: Vec::with_capacity(prealloc),
        }
    }

    /// Attach to an existing shared-memory queue ring using fds received via `SCM_RIGHTS`.
    pub fn attach(
        shm_fd: OwnedFd,
        prod_wake_rx_fd: OwnedFd,
        cons_wake_tx_fd: OwnedFd,
        spin_iters: u32,
    ) -> Result<Self, WorkerDataError> {
        let producer = RingProducer::attach(shm_fd, prod_wake_rx_fd, cons_wake_tx_fd, spin_iters)?;
        Ok(Self::from_producer(producer))
    }

    /// Convert this exclusive producer into a cloneable, thread-safe [`LocalShmQueueMultiProducer`]
    /// backed by [`rvisor_ring::MultiProducer`].
    pub fn into_multi_producer(self) -> LocalShmQueueMultiProducer {
        LocalShmQueueMultiProducer::from_multi_producer(self.producer.into_multi_producer())
    }

    /// Push one message without blocking.
    ///
    /// Returns `Err(WorkerDataError::Ring(RingError::Full))` if the ring has no space right now.
    pub fn try_push(&mut self, msg: &[u8]) -> Result<(), WorkerDataError> {
        encode_single_into(&mut self.tx_buf, msg, self.producer.max_msg_len() as usize)?;
        self.producer.try_push(&self.tx_buf)?;
        Ok(())
    }

    /// Push one message, using `rvisor-ring`'s adaptive spin + `eventfd` sleep until space is
    /// available or `timeout` elapses.
    pub fn push_blocking(
        &mut self,
        msg: &[u8],
        timeout: Option<Duration>,
    ) -> Result<(), WorkerDataError> {
        encode_single_into(&mut self.tx_buf, msg, self.producer.max_msg_len() as usize)?;
        self.producer.push_blocking(&self.tx_buf, timeout)?;
        Ok(())
    }

    /// Pack as many messages from `msgs` as fit into one `rvisor-ring` frame (up to `max_msg_len`)
    /// and push that frame without blocking.
    ///
    /// Returns the number of messages packed and published (`0` only when `msgs` is empty).
    pub fn try_push_batch<B: AsRef<[u8]>>(&mut self, msgs: &[B]) -> Result<usize, WorkerDataError> {
        if msgs.is_empty() {
            return Ok(0);
        }
        let max_len = self.producer.max_msg_len() as usize;
        let packed = pack_batch_chunk(&mut self.tx_buf, msgs, max_len)?;
        self.producer.try_push(&self.tx_buf)?;
        Ok(packed)
    }

    /// Push ALL messages in `msgs`, automatically packing them into maximal `rvisor-ring` frames
    /// (up to `max_msg_len` per frame) and blocking with adaptive spin + `eventfd` when full.
    ///
    /// Returns the number of packed frames written to the shared-memory ring.
    pub fn push_batch_blocking<B: AsRef<[u8]>>(
        &mut self,
        msgs: &[B],
        timeout: Option<Duration>,
    ) -> Result<usize, WorkerDataError> {
        if msgs.is_empty() {
            return Ok(0);
        }
        let max_len = self.producer.max_msg_len() as usize;
        let deadline = timeout.map(|d| Instant::now() + d);
        let mut idx = 0usize;
        let mut frames = 0usize;

        while idx < msgs.len() {
            let packed = pack_batch_chunk(&mut self.tx_buf, &msgs[idx..], max_len)?;
            let rem = match deadline {
                None => None,
                Some(dl) => {
                    let now = Instant::now();
                    if now >= dl {
                        return Err(WorkerDataError::TimedOut);
                    }
                    Some(dl.duration_since(now))
                }
            };
            self.producer.push_blocking(&self.tx_buf, rem)?;
            idx += packed;
            frames += 1;
        }
        Ok(frames)
    }

    /// Close the producer side, waking any sleeping consumer after already-queued items drain.
    pub fn close(&self) {
        self.producer.close();
    }

    /// Returns `true` if either side closed the underlying ring.
    pub fn is_closed(&self) -> bool {
        self.producer.is_closed()
    }

    /// Underlying ring capacity in bytes.
    pub const fn capacity(&self) -> u32 {
        self.producer.capacity()
    }

    /// Maximum raw frame length in bytes.
    pub const fn max_msg_len(&self) -> u32 {
        self.producer.max_msg_len()
    }

    /// Maximum single-message payload length in bytes (`max_msg_len - 1`).
    pub const fn max_payload_len(&self) -> usize {
        (self.producer.max_msg_len() as usize).saturating_sub(1)
    }

    /// Duplicate the `(shm_fd, prod_wake_rx_fd, cons_wake_tx_fd)` triple for cross-process attach.
    pub fn try_clone_handover_fds(&self) -> Result<(OwnedFd, OwnedFd, OwnedFd), WorkerDataError> {
        Ok(self.producer.try_clone_handover_fds()?)
    }

    /// Pollable wakeup fd for backpressure integration with `poll`/`epoll`.
    pub fn wake_raw_fd(&self) -> RawFd {
        self.producer.wake_raw_fd()
    }

    /// Borrowed wakeup fd.
    pub fn wake_fd(&self) -> BorrowedFd<'_> {
        self.producer.wake_fd()
    }

    /// Arm backpressure wakeup on the underlying ring.
    pub fn arm_wakeup(&self, min_free_bytes: usize) -> Result<bool, WorkerDataError> {
        Ok(self.producer.arm_wakeup(min_free_bytes)?)
    }

    /// Disarm backpressure wakeup on the underlying ring.
    pub fn disarm_wakeup(&self) -> Result<(), WorkerDataError> {
        Ok(self.producer.disarm_wakeup()?)
    }

    /// Override adaptive spin count on the underlying ring.
    pub fn set_spin_iters(&mut self, spin_iters: u32) {
        self.producer.set_spin_iters(spin_iters);
    }
}

/// Thread-safe, cloneable multi-producer handle feeding a direct shared-memory single-reader Queue.
///
/// Each handle keeps its own reusable scratch buffer to pack batches lock-free BEFORE briefly
/// acquiring [`rvisor_ring::MultiProducer`]'s ring mutex to publish the packed frame.
#[derive(Debug)]
pub struct LocalShmQueueMultiProducer {
    producer: MultiProducer,
    tx_buf: Vec<u8>,
}

impl Clone for LocalShmQueueMultiProducer {
    fn clone(&self) -> Self {
        Self::from_multi_producer(self.producer.clone())
    }
}

impl LocalShmQueueMultiProducer {
    /// Wrap an existing [`rvisor_ring::MultiProducer`].
    pub fn from_multi_producer(producer: MultiProducer) -> Self {
        let prealloc = (producer.max_msg_len() as usize).min(64 * 1024);
        Self {
            producer,
            tx_buf: Vec::with_capacity(prealloc),
        }
    }

    /// Push one message without blocking.
    pub fn try_push(&mut self, msg: &[u8]) -> Result<(), WorkerDataError> {
        encode_single_into(&mut self.tx_buf, msg, self.producer.max_msg_len() as usize)?;
        self.producer.try_push(&self.tx_buf)?;
        Ok(())
    }

    /// Push one message, blocking with adaptive spin + `eventfd` up to `timeout`.
    pub fn push_blocking(
        &mut self,
        msg: &[u8],
        timeout: Option<Duration>,
    ) -> Result<(), WorkerDataError> {
        encode_single_into(&mut self.tx_buf, msg, self.producer.max_msg_len() as usize)?;
        self.producer.push_blocking(&self.tx_buf, timeout)?;
        Ok(())
    }

    /// Pack and push all messages in `msgs` across one or more `rvisor-ring` frames.
    pub fn push_batch_blocking<B: AsRef<[u8]>>(
        &mut self,
        msgs: &[B],
        timeout: Option<Duration>,
    ) -> Result<usize, WorkerDataError> {
        if msgs.is_empty() {
            return Ok(0);
        }
        let max_len = self.producer.max_msg_len() as usize;
        let deadline = timeout.map(|d| Instant::now() + d);
        let mut idx = 0usize;
        let mut frames = 0usize;

        while idx < msgs.len() {
            let packed = pack_batch_chunk(&mut self.tx_buf, &msgs[idx..], max_len)?;
            let rem = match deadline {
                None => None,
                Some(dl) => {
                    let now = Instant::now();
                    if now >= dl {
                        return Err(WorkerDataError::TimedOut);
                    }
                    Some(dl.duration_since(now))
                }
            };
            self.producer.push_blocking(&self.tx_buf, rem)?;
            idx += packed;
            frames += 1;
        }
        Ok(frames)
    }

    /// Close the shared producer endpoint.
    pub fn close(&self) {
        self.producer.close();
    }

    /// Returns `true` if either side is closed.
    pub fn is_closed(&self) -> bool {
        self.producer.is_closed()
    }

    /// Underlying ring capacity in bytes.
    pub const fn capacity(&self) -> u32 {
        self.producer.capacity()
    }

    /// Underlying ring `max_msg_len` in bytes.
    pub const fn max_msg_len(&self) -> u32 {
        self.producer.max_msg_len()
    }
}

/// Exclusive single-reader endpoint for a direct shared-memory Queue over `rvisor-ring`.
///
/// Transparently unpacks both single-message frames and packed batch frames while reusing a single
/// internal receive buffer (`rx_buf`) with zero per-frame allocation.
#[derive(Debug)]
pub struct LocalShmQueueConsumer {
    consumer: RingConsumer,
    rx_buf: Vec<u8>,
    batch_offset: usize,
    batch_remaining: u32,
}

impl LocalShmQueueConsumer {
    /// Wrap an existing [`rvisor_ring::RingConsumer`].
    pub fn from_consumer(consumer: RingConsumer) -> Self {
        let prealloc = (consumer.max_msg_len() as usize).min(64 * 1024);
        Self {
            consumer,
            rx_buf: Vec::with_capacity(prealloc),
            batch_offset: 0,
            batch_remaining: 0,
        }
    }

    /// Attach to an existing shared-memory queue ring using fds received via `SCM_RIGHTS`.
    pub fn attach(
        shm_fd: OwnedFd,
        cons_wake_rx_fd: OwnedFd,
        prod_wake_tx_fd: OwnedFd,
        spin_iters: u32,
    ) -> Result<Self, WorkerDataError> {
        let consumer = RingConsumer::attach(shm_fd, cons_wake_rx_fd, prod_wake_tx_fd, spin_iters)?;
        Ok(Self::from_consumer(consumer))
    }

    /// Pop one message into `out` without blocking.
    ///
    /// Returns `Err(WorkerDataError::Ring(RingError::Empty))` if no message is currently buffered.
    pub fn try_pop(&mut self, out: &mut Vec<u8>) -> Result<usize, WorkerDataError> {
        if self.batch_remaining > 0 {
            return self.pop_from_buffered_batch(out);
        }
        self.consumer.try_pop(&mut self.rx_buf)?;
        self.decode_newly_popped_one(out)
    }

    /// Pop one message into `out`, spinning adaptively and sleeping on `eventfd` until data
    /// arrives, the producer closes, or `timeout` elapses.
    pub fn pop_blocking(
        &mut self,
        out: &mut Vec<u8>,
        timeout: Option<Duration>,
    ) -> Result<usize, WorkerDataError> {
        if self.batch_remaining > 0 {
            return self.pop_from_buffered_batch(out);
        }
        self.consumer.pop_blocking(&mut self.rx_buf, timeout)?;
        self.decode_newly_popped_one(out)
    }

    /// Zero-allocation batch drain: if a batch is already partially buffered or once one ring frame
    /// arrives (blocking up to `timeout`), yields every `&[u8]` message in that frame directly to
    /// `on_msg` without allocating a `Vec<u8>` per message!
    ///
    /// Returns the number of messages yielded (`>= 1`).
    pub fn drain_frame_blocking<F>(
        &mut self,
        timeout: Option<Duration>,
        mut on_msg: F,
    ) -> Result<usize, WorkerDataError>
    where
        F: FnMut(&[u8]),
    {
        if self.batch_remaining > 0 {
            return self.drain_buffered_batch(&mut on_msg);
        }
        self.consumer.pop_blocking(&mut self.rx_buf, timeout)?;
        self.dispatch_rx_buf_to_callback(&mut on_msg)
    }

    /// Non-blocking zero-allocation drain of one ring frame (or the remainder of the current
    /// buffered batch) directly into `on_msg`.
    pub fn try_drain_frame<F>(&mut self, mut on_msg: F) -> Result<usize, WorkerDataError>
    where
        F: FnMut(&[u8]),
    {
        if self.batch_remaining > 0 {
            return self.drain_buffered_batch(&mut on_msg);
        }
        self.consumer.try_pop(&mut self.rx_buf)?;
        self.dispatch_rx_buf_to_callback(&mut on_msg)
    }

    /// Pop up to `max_items` messages into `out`, blocking for at least one message up to
    /// `timeout` and then draining any immediately available buffered/queued messages without
    /// blocking further.
    pub fn pop_batch_blocking(
        &mut self,
        out: &mut Vec<Vec<u8>>,
        max_items: usize,
        timeout: Option<Duration>,
    ) -> Result<usize, WorkerDataError> {
        if max_items == 0 {
            return Ok(0);
        }
        let mut popped = 0usize;
        let mut first = Vec::new();
        self.pop_blocking(&mut first, timeout)?;
        out.push(first);
        popped += 1;

        while popped < max_items {
            let mut item = Vec::new();
            match self.try_pop(&mut item) {
                Ok(_) => {
                    out.push(item);
                    popped += 1;
                }
                Err(WorkerDataError::Ring(RingError::Empty)) | Err(WorkerDataError::Closed) => {
                    break;
                }
                Err(err) => return Err(err),
            }
        }
        Ok(popped)
    }

    fn decode_newly_popped_one(&mut self, out: &mut Vec<u8>) -> Result<usize, WorkerDataError> {
        let Some(&tag) = self.rx_buf.first() else {
            return Err(WorkerDataError::Protocol("empty shm queue frame".into()));
        };
        match tag {
            TAG_SINGLE => {
                out.clear();
                out.extend_from_slice(&self.rx_buf[1..]);
                Ok(out.len())
            }
            TAG_BATCH => {
                let count = parse_batch_frame_header(&self.rx_buf)?;
                self.batch_offset = BATCH_HEADER_LEN;
                self.batch_remaining = count;
                self.pop_from_buffered_batch(out)
            }
            other => Err(WorkerDataError::Protocol(format!(
                "unknown shm queue frame tag 0x{other:02x}"
            ))),
        }
    }

    fn pop_from_buffered_batch(&mut self, out: &mut Vec<u8>) -> Result<usize, WorkerDataError> {
        let slice = next_batch_item(&self.rx_buf, &mut self.batch_offset)?;
        self.batch_remaining -= 1;
        out.clear();
        out.extend_from_slice(slice);
        Ok(out.len())
    }

    fn dispatch_rx_buf_to_callback<F>(&mut self, on_msg: &mut F) -> Result<usize, WorkerDataError>
    where
        F: FnMut(&[u8]),
    {
        let Some(&tag) = self.rx_buf.first() else {
            return Err(WorkerDataError::Protocol("empty shm queue frame".into()));
        };
        match tag {
            TAG_SINGLE => {
                on_msg(&self.rx_buf[1..]);
                Ok(1)
            }
            TAG_BATCH => {
                let count = parse_batch_frame_header(&self.rx_buf)?;
                self.batch_offset = BATCH_HEADER_LEN;
                self.batch_remaining = count;
                self.drain_buffered_batch(on_msg)
            }
            other => Err(WorkerDataError::Protocol(format!(
                "unknown shm queue frame tag 0x{other:02x}"
            ))),
        }
    }

    fn drain_buffered_batch<F>(&mut self, on_msg: &mut F) -> Result<usize, WorkerDataError>
    where
        F: FnMut(&[u8]),
    {
        let count = self.batch_remaining as usize;
        let mut yielded = 0usize;
        while self.batch_remaining > 0 {
            let slice = next_batch_item(&self.rx_buf, &mut self.batch_offset)?;
            self.batch_remaining -= 1;
            on_msg(slice);
            yielded += 1;
        }
        debug_assert_eq!(yielded, count);
        Ok(yielded)
    }

    /// Close the consumer endpoint, waking any blocked producer.
    pub fn close(&self) {
        self.consumer.close();
    }

    /// Returns `true` if either side closed the ring.
    pub fn is_closed(&self) -> bool {
        self.consumer.is_closed()
    }

    /// Underlying ring capacity in bytes.
    pub const fn capacity(&self) -> u32 {
        self.consumer.capacity()
    }

    /// Underlying ring `max_msg_len` in bytes.
    pub const fn max_msg_len(&self) -> u32 {
        self.consumer.max_msg_len()
    }

    /// Duplicate the `(shm_fd, cons_wake_rx_fd, prod_wake_tx_fd)` triple for cross-process attach.
    pub fn try_clone_handover_fds(&self) -> Result<(OwnedFd, OwnedFd, OwnedFd), WorkerDataError> {
        Ok(self.consumer.try_clone_handover_fds()?)
    }

    /// Pollable wakeup fd for external `poll`/`epoll` integration.
    pub fn wake_raw_fd(&self) -> RawFd {
        self.consumer.wake_raw_fd()
    }

    /// Borrowed wakeup fd.
    pub fn wake_fd(&self) -> BorrowedFd<'_> {
        self.consumer.wake_fd()
    }

    /// Arm wakeup notifications on the underlying ring (returns `Ok(false)` immediately if buffered
    /// batch items are already waiting locally).
    pub fn arm_wakeup(&self) -> Result<bool, WorkerDataError> {
        if self.batch_remaining > 0 {
            return Ok(false);
        }
        Ok(self.consumer.arm_wakeup()?)
    }

    /// Disarm wakeup notifications on the underlying ring.
    pub fn disarm_wakeup(&self) -> Result<(), WorkerDataError> {
        Ok(self.consumer.disarm_wakeup()?)
    }

    /// Override adaptive spin count on the underlying ring.
    pub fn set_spin_iters(&mut self, spin_iters: u32) {
        self.consumer.set_spin_iters(spin_iters);
    }
}

#[inline]
fn encode_single_into(
    out: &mut Vec<u8>,
    msg: &[u8],
    max_len: usize,
) -> Result<(), WorkerDataError> {
    let needed = msg
        .len()
        .checked_add(1)
        .ok_or(WorkerDataError::MessageTooLarge {
            len: usize::MAX,
            max: max_len,
        })?;
    if needed > max_len {
        return Err(WorkerDataError::MessageTooLarge {
            len: needed,
            max: max_len,
        });
    }
    out.clear();
    out.push(TAG_SINGLE);
    out.extend_from_slice(msg);
    Ok(())
}

/// Pack as many leading messages from `msgs` as fit into `out` within `max_len` bytes.
fn pack_batch_chunk<B: AsRef<[u8]>>(
    out: &mut Vec<u8>,
    msgs: &[B],
    max_len: usize,
) -> Result<usize, WorkerDataError> {
    let first = msgs[0].as_ref();
    // If only one message is provided (or even one message wouldn't fit a 5+4 byte batch header
    // but fits the 1-byte single frame), emit a compact single frame.
    let single_needed = first
        .len()
        .checked_add(1)
        .ok_or(WorkerDataError::MessageTooLarge {
            len: usize::MAX,
            max: max_len,
        })?;
    if msgs.len() == 1 || BATCH_HEADER_LEN + 4 + first.len() > max_len {
        if single_needed > max_len {
            return Err(WorkerDataError::MessageTooLarge {
                len: single_needed,
                max: max_len,
            });
        }
        out.clear();
        out.push(TAG_SINGLE);
        out.extend_from_slice(first);
        return Ok(1);
    }

    out.clear();
    out.push(TAG_BATCH);
    out.extend_from_slice(&0u32.to_le_bytes());

    let mut packed = 0usize;
    for item in msgs.iter().take(MAX_BATCH_ITEMS) {
        let bytes = item.as_ref();
        let entry_len = bytes
            .len()
            .checked_add(4)
            .ok_or(WorkerDataError::MessageTooLarge {
                len: usize::MAX,
                max: max_len,
            })?;
        if out.len() + entry_len > max_len {
            break;
        }
        out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(bytes);
        packed += 1;
    }

    debug_assert!(packed >= 1);
    out[1..5].copy_from_slice(&(packed as u32).to_le_bytes());
    Ok(packed)
}

#[inline]
fn parse_batch_frame_header(buf: &[u8]) -> Result<u32, WorkerDataError> {
    if buf.len() < BATCH_HEADER_LEN {
        return Err(WorkerDataError::Protocol(
            "truncated shm queue batch header".into(),
        ));
    }
    let count = u32::from_le_bytes([buf[1], buf[2], buf[3], buf[4]]);
    if count == 0 || (count as usize) > MAX_BATCH_ITEMS {
        return Err(WorkerDataError::Protocol(format!(
            "invalid shm queue batch count {count}"
        )));
    }
    Ok(count)
}

#[inline]
fn next_batch_item<'a>(buf: &'a [u8], offset: &mut usize) -> Result<&'a [u8], WorkerDataError> {
    let end_len = offset
        .checked_add(4)
        .ok_or_else(|| WorkerDataError::Protocol("shm batch offset overflow".into()))?;
    if end_len > buf.len() {
        return Err(WorkerDataError::Protocol(
            "truncated shm batch item length".into(),
        ));
    }
    let len = u32::from_le_bytes([
        buf[*offset],
        buf[*offset + 1],
        buf[*offset + 2],
        buf[*offset + 3],
    ]) as usize;
    let end = end_len
        .checked_add(len)
        .ok_or_else(|| WorkerDataError::Protocol("shm batch item end overflow".into()))?;
    if end > buf.len() {
        return Err(WorkerDataError::Protocol(
            "truncated shm batch item payload".into(),
        ));
    }
    *offset = end;
    Ok(&buf[end_len..end])
}

// ===========================================================================
// Competing Multi-Reader Broker Mode (`LocalMultiReaderQueue`)
// ===========================================================================

#[derive(Clone, Debug)]
struct QueuedItem {
    seq: u64,
    attempts: u32,
    payload: Vec<u8>,
}

#[derive(Clone, Debug)]
struct InFlightItem {
    item: QueuedItem,
    #[allow(dead_code)]
    consumer_id: u64,
    deadline: Instant,
}

struct MultiReaderInner {
    capacity: usize,
    default_visibility: Duration,
    next_seq: u64,
    next_delivery_id: u64,
    ready: VecDeque<QueuedItem>,
    in_flight: HashMap<u64, InFlightItem>,
    /// Min-heap of `(deadline, delivery_id)` for O(1) expiry checks on `get`.
    expiries: BinaryHeap<Reverse<(Instant, u64)>>,
}

impl MultiReaderInner {
    fn reclaim_expired_at(&mut self, now: Instant) -> usize {
        let mut reclaimed = 0usize;
        while let Some(&Reverse((dl, delivery_id))) = self.expiries.peek() {
            if dl > now {
                break;
            }
            self.expiries.pop();
            let expired = self
                .in_flight
                .get(&delivery_id)
                .is_some_and(|entry| entry.deadline == dl);
            if expired && let Some(entry) = self.in_flight.remove(&delivery_id) {
                self.ready.push_front(entry.item);
                reclaimed += 1;
            }
        }
        reclaimed
    }

    fn total_len(&self) -> usize {
        self.ready.len() + self.in_flight.len()
    }
}

/// Same-worker competing multi-reader queue with delivery IDs, visibility timeouts, `ack`, and
/// `nack`.
///
/// Serves both `WorkerDataDaemon`'s multi-reader `Queue*` RPCs and direct single-vs-multi-reader
/// same-machine benchmarks.
pub struct LocalMultiReaderQueue {
    inner: Mutex<MultiReaderInner>,
    ready_cv: Condvar,
}

impl std::fmt::Debug for LocalMultiReaderQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("LocalMultiReaderQueue")
            .field("capacity", &guard.capacity)
            .field("ready", &guard.ready.len())
            .field("in_flight", &guard.in_flight.len())
            .finish()
    }
}

impl LocalMultiReaderQueue {
    /// Create a bounded competing multi-reader queue.
    pub fn new(capacity: usize, default_visibility: Duration) -> Result<Self, WorkerDataError> {
        if capacity == 0 {
            return Err(WorkerDataError::InvalidConfig(
                "queue capacity must be >= 1".into(),
            ));
        }
        Ok(Self {
            inner: Mutex::new(MultiReaderInner {
                capacity,
                default_visibility,
                next_seq: 0,
                next_delivery_id: 1,
                ready: VecDeque::with_capacity(capacity.min(4096)),
                in_flight: HashMap::new(),
                expiries: BinaryHeap::new(),
            }),
            ready_cv: Condvar::new(),
        })
    }

    /// Enqueue a single payload, returning its assigned sequence number.
    pub fn put(&self, payload: Vec<u8>) -> Result<u64, WorkerDataError> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.reclaim_expired_at(Instant::now());
        if guard.total_len() >= guard.capacity {
            return Err(WorkerDataError::QueueFull);
        }
        let seq = guard.next_seq;
        guard.next_seq += 1;
        guard.ready.push_back(QueuedItem {
            seq,
            attempts: 0,
            payload,
        });
        drop(guard);
        self.ready_cv.notify_one();
        Ok(seq)
    }

    /// Enqueue a batch of borrowed slices atomically, returning `(first_seq, count, new_depth)`.
    pub fn put_batch_slices<'a, I>(&self, items: I) -> Result<(u64, u32, u32), WorkerDataError>
    where
        I: ExactSizeIterator<Item = &'a [u8]>,
    {
        let count = items.len();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if count == 0 {
            return Ok((guard.next_seq, 0, guard.total_len() as u32));
        }
        guard.reclaim_expired_at(Instant::now());
        if guard.total_len().saturating_add(count) > guard.capacity {
            return Err(WorkerDataError::QueueFull);
        }
        let first_seq = guard.next_seq;
        for slice in items {
            let seq = guard.next_seq;
            guard.next_seq += 1;
            guard.ready.push_back(QueuedItem {
                seq,
                attempts: 0,
                payload: slice.to_vec(),
            });
        }
        let depth = guard.total_len() as u32;
        drop(guard);
        self.ready_cv.notify_all();
        Ok((first_seq, count as u32, depth))
    }

    /// Claim up to `max_items` ready messages at an explicit monotonic timestamp `now` (enabling
    /// deterministic visibility-timeout tests).
    pub fn get_at(
        &self,
        consumer_id: u64,
        max_items: usize,
        visibility_timeout: Option<Duration>,
        now: Instant,
    ) -> Vec<QueueDelivery> {
        self.get_capped_at(consumer_id, max_items, usize::MAX, visibility_timeout, now)
            .unwrap_or_default()
    }

    /// Claim up to `max_items` ready messages whose serialized `RVDR` delivery payload stays within
    /// `max_frame_bytes` (each delivery uses `24 + payload.len()` bytes after the 24-byte header).
    ///
    /// Never moves an item to `in_flight` if even the first ready item cannot fit in
    /// `max_frame_bytes`, returning `Err(WorkerDataError::MessageTooLarge)` instead of leaking an
    /// undeliverable lease.
    pub fn get_capped_at(
        &self,
        consumer_id: u64,
        max_items: usize,
        max_frame_bytes: usize,
        visibility_timeout: Option<Duration>,
        now: Instant,
    ) -> Result<Vec<QueueDelivery>, WorkerDataError> {
        if max_items == 0 {
            return Ok(Vec::new());
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.reclaim_expired_at(now);
        let vis = visibility_timeout.unwrap_or(guard.default_visibility);
        let deadline = now.checked_add(vis).unwrap_or(now);

        const FRAME_OVERHEAD: usize = 24; // 20-byte RVDR header + 4-byte count
        const PER_ITEM_OVERHEAD: usize = 24; // delivery_id(8) + seq(8) + attempts(4) + len(4)
        let mut used_bytes = FRAME_OVERHEAD;

        let take = max_items.min(guard.ready.len());
        let mut out = Vec::with_capacity(take.min(256));
        for _ in 0..take {
            let Some(front) = guard.ready.front() else {
                break;
            };
            let item_bytes = PER_ITEM_OVERHEAD.saturating_add(front.payload.len());
            if used_bytes.saturating_add(item_bytes) > max_frame_bytes {
                if out.is_empty() {
                    return Err(WorkerDataError::MessageTooLarge {
                        len: used_bytes.saturating_add(item_bytes),
                        max: max_frame_bytes,
                    });
                }
                break;
            }
            if let Some(mut item) = guard.ready.pop_front() {
                used_bytes += item_bytes;
                item.attempts = item.attempts.saturating_add(1);
                let delivery_id = guard.next_delivery_id;
                guard.next_delivery_id += 1;
                let delivery = QueueDelivery {
                    delivery_id,
                    seq: item.seq,
                    attempts: item.attempts,
                    payload: item.payload.clone(),
                };
                guard.in_flight.insert(
                    delivery_id,
                    InFlightItem {
                        item,
                        consumer_id,
                        deadline,
                    },
                );
                guard.expiries.push(Reverse((deadline, delivery_id)));
                out.push(delivery);
            }
        }
        Ok(out)
    }

    /// Claim up to `max_items` ready messages using `Instant::now()`.
    pub fn get(
        &self,
        consumer_id: u64,
        max_items: usize,
        visibility_timeout: Option<Duration>,
    ) -> Vec<QueueDelivery> {
        self.get_at(consumer_id, max_items, visibility_timeout, Instant::now())
    }

    /// Claim at least one item (up to `max_items`), waiting on a condition variable up to `timeout`
    /// if the queue is currently empty.
    pub fn get_blocking(
        &self,
        consumer_id: u64,
        max_items: usize,
        visibility_timeout: Option<Duration>,
        timeout: Option<Duration>,
    ) -> Vec<QueueDelivery> {
        if max_items == 0 {
            return Vec::new();
        }
        let deadline = timeout.map(|d| Instant::now() + d);
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let now = Instant::now();
            guard.reclaim_expired_at(now);
            if !guard.ready.is_empty() {
                let vis = visibility_timeout.unwrap_or(guard.default_visibility);
                let vis_dl = now.checked_add(vis).unwrap_or(now);
                let take = max_items.min(guard.ready.len());
                let mut out = Vec::with_capacity(take);
                for _ in 0..take {
                    if let Some(mut item) = guard.ready.pop_front() {
                        item.attempts = item.attempts.saturating_add(1);
                        let delivery_id = guard.next_delivery_id;
                        guard.next_delivery_id += 1;
                        let delivery = QueueDelivery {
                            delivery_id,
                            seq: item.seq,
                            attempts: item.attempts,
                            payload: item.payload.clone(),
                        };
                        guard.in_flight.insert(
                            delivery_id,
                            InFlightItem {
                                item,
                                consumer_id,
                                deadline: vis_dl,
                            },
                        );
                        guard.expiries.push(Reverse((vis_dl, delivery_id)));
                        out.push(delivery);
                    }
                }
                return out;
            }

            let next_expiry = guard.expiries.peek().map(|Reverse((dl, _))| *dl);
            let wake_at = match (deadline, next_expiry) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };

            match wake_at {
                Some(target) => {
                    if now >= target {
                        if let Some(dl) = deadline
                            && now >= dl
                        {
                            return Vec::new();
                        }
                        continue;
                    }
                    let wait = target.duration_since(now);
                    let (g, _) = self
                        .ready_cv
                        .wait_timeout(guard, wait)
                        .unwrap_or_else(|e| e.into_inner());
                    guard = g;
                }
                None => {
                    guard = self.ready_cv.wait(guard).unwrap_or_else(|e| e.into_inner());
                }
            }
        }
    }

    /// Acknowledge a single delivery, permanently removing it from `in_flight`.
    ///
    /// Returns `Ok(())` on success or `Err(WorkerDataError::DeliveryNotFound(id))` if already
    /// acked, nacked, or expired.
    pub fn ack(&self, delivery_id: u64) -> Result<(), WorkerDataError> {
        self.ack_at(delivery_id, Instant::now())
    }

    /// Deterministic manual-time `ack`.
    pub fn ack_at(&self, delivery_id: u64, now: Instant) -> Result<(), WorkerDataError> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.reclaim_expired_at(now);
        if guard.in_flight.remove(&delivery_id).is_some() {
            Ok(())
        } else {
            Err(WorkerDataError::DeliveryNotFound(delivery_id))
        }
    }

    /// Acknowledge a batch of delivery IDs, returning the count of valid active deliveries removed.
    pub fn ack_batch(&self, delivery_ids: &[u64]) -> u32 {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.reclaim_expired_at(Instant::now());
        let mut acked = 0u32;
        for &id in delivery_ids {
            if guard.in_flight.remove(&id).is_some() {
                acked += 1;
            }
        }
        acked
    }

    /// Negative-acknowledge a delivery, immediately returning it to the front of the ready queue.
    pub fn nack(&self, delivery_id: u64) -> Result<(), WorkerDataError> {
        self.nack_at(delivery_id, Instant::now())
    }

    /// Deterministic manual-time `nack`.
    pub fn nack_at(&self, delivery_id: u64, now: Instant) -> Result<(), WorkerDataError> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.reclaim_expired_at(now);
        let Some(entry) = guard.in_flight.remove(&delivery_id) else {
            return Err(WorkerDataError::DeliveryNotFound(delivery_id));
        };
        guard.ready.push_front(entry.item);
        drop(guard);
        self.ready_cv.notify_one();
        Ok(())
    }

    /// Negative-acknowledge a batch of delivery IDs, returning the count released back to ready.
    pub fn nack_batch(&self, delivery_ids: &[u64]) -> u32 {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.reclaim_expired_at(Instant::now());
        let mut nacked = 0u32;
        for &id in delivery_ids {
            if let Some(entry) = guard.in_flight.remove(&id) {
                guard.ready.push_front(entry.item);
                nacked += 1;
            }
        }
        drop(guard);
        if nacked > 0 {
            self.ready_cv.notify_all();
        }
        nacked
    }

    /// Explicitly reclaim any deliveries whose visibility timeout elapsed by `now`.
    pub fn reclaim_expired_at(&self, now: Instant) -> usize {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let n = guard.reclaim_expired_at(now);
        drop(guard);
        if n > 0 {
            self.ready_cv.notify_all();
        }
        n
    }

    /// Current total queue depth (`ready + in_flight`).
    pub fn depth(&self) -> usize {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.total_len()
    }

    /// Current number of ready (unclaimed) items.
    pub fn ready_len(&self) -> usize {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.ready.len()
    }

    /// Current number of in-flight (claimed) items.
    pub fn in_flight_len(&self) -> usize {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.in_flight.len()
    }
}
