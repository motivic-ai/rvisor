use std::os::fd::{BorrowedFd, OwnedFd, RawFd};
use std::time::{Duration, Instant};

use rvisor_ring::{MultiProducer, RingConsumer, RingError, RingProducer, SpinPolicy};

use crate::error::WorkerDataError;
use crate::proto::{BatchSliceIter, MAX_BATCH_ITEMS};

/// Tag byte identifying a single unbatched message frame (`[0x00][payload...]`).
const TAG_SINGLE: u8 = 0x00;

/// Tag byte identifying a packed batch frame (`[0x01][count: u32 LE]([len: u32 LE][payload])...`).
const TAG_BATCH: u8 = 0x01;

/// Fixed header overhead of a packed batch frame (`tag: u8 + count: u32`).
const BATCH_HEADER_LEN: usize = 5;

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
        let producer = RingProducer::attach(
            shm_fd,
            prod_wake_rx_fd,
            cons_wake_tx_fd,
            SpinPolicy::Iters(spin_iters),
        )?;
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
    /// Pre-validates all item lengths before sending any partial chunks so an oversized item later
    /// in `msgs` never causes partial publication.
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
        validate_batch_item_lengths(msgs, max_len)?;
        let deadline = timeout.and_then(|d| Instant::now().checked_add(d));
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

    /// Override pre-sleep [`SpinPolicy`] on the underlying ring.
    pub fn set_spin_policy(&mut self, policy: SpinPolicy) {
        self.producer.set_spin_policy(policy);
    }

    /// Return the active pre-sleep [`SpinPolicy`] on the underlying ring.
    pub const fn spin_policy(&self) -> SpinPolicy {
        self.producer.spin_policy()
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
    ///
    /// Pre-validates all item lengths before sending any partial chunks.
    pub fn push_batch_blocking<B: AsRef<[u8]>>(
        &mut self,
        msgs: &[B],
        timeout: Option<Duration>,
    ) -> Result<usize, WorkerDataError> {
        if msgs.is_empty() {
            return Ok(0);
        }
        let max_len = self.producer.max_msg_len() as usize;
        validate_batch_item_lengths(msgs, max_len)?;
        let deadline = timeout.and_then(|d| Instant::now().checked_add(d));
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
        let consumer = RingConsumer::attach(
            shm_fd,
            cons_wake_rx_fd,
            prod_wake_tx_fd,
            SpinPolicy::Iters(spin_iters),
        )?;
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
        self.batch_remaining = 0;
        self.batch_offset = 0;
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
                // Validate the entire packed batch (every length-prefixed slice + exact EOF)
                // up-front before setting `batch_remaining` so a torn/corrupt frame can never
                // permanently wedge the consumer.
                let _ =
                    BatchSliceIter::parse_exact(&self.rx_buf[BATCH_HEADER_LEN..], count as usize)?;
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
        let slice = match next_batch_item(&self.rx_buf, &mut self.batch_offset) {
            Ok(s) => s,
            Err(err) => {
                self.batch_remaining = 0;
                self.batch_offset = 0;
                return Err(err);
            }
        };
        self.batch_remaining -= 1;
        out.clear();
        out.extend_from_slice(slice);
        Ok(out.len())
    }

    fn dispatch_rx_buf_to_callback<F>(&mut self, on_msg: &mut F) -> Result<usize, WorkerDataError>
    where
        F: FnMut(&[u8]),
    {
        self.batch_remaining = 0;
        self.batch_offset = 0;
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
                // Validate the entire packed batch (all items + exact EOF) BEFORE invoking
                // `on_msg` or mutating cursor state.
                let iter =
                    BatchSliceIter::parse_exact(&self.rx_buf[BATCH_HEADER_LEN..], count as usize)?;
                let mut yielded = 0usize;
                for slice in iter {
                    on_msg(slice);
                    yielded += 1;
                }
                Ok(yielded)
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
            let slice = match next_batch_item(&self.rx_buf, &mut self.batch_offset) {
                Ok(s) => s,
                Err(err) => {
                    self.batch_remaining = 0;
                    self.batch_offset = 0;
                    return Err(err);
                }
            };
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

    /// Override pre-sleep [`SpinPolicy`] on the underlying ring.
    pub fn set_spin_policy(&mut self, policy: SpinPolicy) {
        self.consumer.set_spin_policy(policy);
    }

    /// Return the active pre-sleep [`SpinPolicy`] on the underlying ring.
    pub const fn spin_policy(&self) -> SpinPolicy {
        self.consumer.spin_policy()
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

#[inline]
fn validate_batch_item_lengths<B: AsRef<[u8]>>(
    msgs: &[B],
    max_len: usize,
) -> Result<(), WorkerDataError> {
    for item in msgs {
        let needed =
            item.as_ref()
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
    }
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
    if msgs.len() == 1
        || BATCH_HEADER_LEN
            .saturating_add(4)
            .saturating_add(first.len())
            > max_len
    {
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
        if out.len().saturating_add(entry_len) > max_len {
            break;
        }
        let item_len =
            u32::try_from(bytes.len()).map_err(|_| WorkerDataError::MessageTooLarge {
                len: entry_len,
                max: max_len,
            })?;
        out.extend_from_slice(&item_len.to_le_bytes());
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
