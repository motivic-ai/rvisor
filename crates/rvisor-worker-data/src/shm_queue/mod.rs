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
//! visibility timeouts with exact O(log N) expiry tracking via `BTreeSet` cleaned immediately on
//! `ack`/`nack`, FIFO reclaim ordering, `ack`, and `nack`) so multi-reader queues run locally
//! without network hops and can be benchmarked directly against single-reader `ShmRing` on the
//! same machine.

mod multi_reader;
mod ring;

pub use multi_reader::{
    InFlightItemSnapshot, LocalMultiReaderQueue, LocalQueueSnapshot, QueuedItemSnapshot,
};
pub use ring::{LocalShmQueueConsumer, LocalShmQueueMultiProducer, LocalShmQueueProducer};

use std::time::Duration;

use rvisor_ring::{RingConfig, ShmRing};

use crate::error::WorkerDataError;

/// Default shared-memory ring data-region capacity for direct single-reader queues (1 MiB,
/// sized for L2 cache residency).
pub const DEFAULT_SHM_QUEUE_RING_CAPACITY: u32 = 1024 * 1024;

/// Default maximum packed frame length for direct single-reader queues (64 KiB, aligned with
/// `tests/bench.rs` and `BENCHMARKS.md`).
pub const DEFAULT_SHM_QUEUE_MAX_MSG_LEN: u32 = 64 * 1024;

/// Default busy-spin iterations before a direct single-reader queue sleeps. Chosen by
/// `benches/ring_spin.rs` (the record is in the crate's `BENCHMARKS.md`): about 18 µs on the
/// host it ran on.
pub const DEFAULT_SHM_QUEUE_SPIN_ITERS: u32 = 1024;

/// Hard upper bound on queue visibility timeouts (24 hours), preventing monotonic `Instant`
/// overflow when callers supply untrusted durations over the wire.
pub const MAX_VISIBILITY_TIMEOUT_MS: u64 = 24 * 60 * 60 * 1000;

/// Hard upper bound on queue visibility timeouts as a [`Duration`].
pub const MAX_VISIBILITY_TIMEOUT: Duration = Duration::from_millis(MAX_VISIBILITY_TIMEOUT_MS);

/// Default [`RingConfig`] for direct shared-memory single-reader queues (1 MiB L2-resident ring,
/// 64 KiB max packed frame, [`DEFAULT_SHM_QUEUE_SPIN_ITERS`] spin iterations).
pub fn default_shm_queue_ring_config() -> RingConfig {
    RingConfig::new(
        DEFAULT_SHM_QUEUE_RING_CAPACITY,
        DEFAULT_SHM_QUEUE_MAX_MSG_LEN,
    )
    .expect("default shm queue ring constants are valid")
    .with_spin_iters(DEFAULT_SHM_QUEUE_SPIN_ITERS)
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
