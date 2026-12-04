use std::future::Future;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::task::{Poll, Waker};

use tokio::sync::Notify;

/// Fixed lock-free ring buffer capacity for queue-wait latency percentiles.
const QUEUE_WAIT_RING_LEN: usize = 512;

pub(super) enum Either<A, B> {
    Left(A),
    Right(B),
}

pub(super) async fn race_biased<A, B, FA, FB>(fut_a: FA, fut_b: FB) -> Either<A, B>
where
    FA: Future<Output = A>,
    FB: Future<Output = B>,
{
    let mut fut_a = std::pin::pin!(fut_a);
    let mut fut_b = std::pin::pin!(fut_b);
    std::future::poll_fn(|cx| {
        if let Poll::Ready(a) = fut_a.as_mut().poll(cx) {
            return Poll::Ready(Either::Left(a));
        }
        if let Poll::Ready(b) = fut_b.as_mut().poll(cx) {
            return Poll::Ready(Either::Right(b));
        }
        Poll::Pending
    })
    .await
}

/// Per-request / per-stream cancellation primitive woken immediately on replica or router drain timeout.
pub(super) struct DrainCancelToken {
    cancelled: AtomicBool,
    waker: Mutex<Option<Waker>>,
    notify: Notify,
}

impl DrainCancelToken {
    pub(super) fn new() -> Self {
        Self {
            cancelled: AtomicBool::new(false),
            waker: Mutex::new(None),
            notify: Notify::new(),
        }
    }

    pub(super) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub(super) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        if let Some(w) = self.waker.lock().unwrap().take() {
            w.wake();
        }
        self.notify.notify_waiters();
    }

    pub(super) fn register_waker(&self, waker: &Waker) {
        let mut slot = self.waker.lock().unwrap();
        match slot.as_mut() {
            Some(existing) if existing.will_wake(waker) => {}
            _ => *slot = Some(waker.clone()),
        }
    }

    pub(super) async fn cancelled(&self) {
        let notified = self.notify.notified();
        if self.is_cancelled() {
            return;
        }
        notified.await;
    }
}

/// Lock-free fixed-size ring buffer recording replica-acquire / scale-from-zero queue wait times.
pub(super) struct QueueWaitTracker {
    samples: Box<[AtomicU64; QUEUE_WAIT_RING_LEN]>,
    cursor: AtomicUsize,
    count: AtomicU64,
}

impl QueueWaitTracker {
    pub(super) fn new() -> Self {
        let vec: Vec<AtomicU64> = (0..QUEUE_WAIT_RING_LEN)
            .map(|_| AtomicU64::new(0))
            .collect();
        let samples: Box<[AtomicU64; QUEUE_WAIT_RING_LEN]> = vec
            .into_boxed_slice()
            .try_into()
            .unwrap_or_else(|_| unreachable!());
        Self {
            samples,
            cursor: AtomicUsize::new(0),
            count: AtomicU64::new(0),
        }
    }

    pub(super) fn record_us(&self, wait_us: u64) {
        let idx = self.cursor.fetch_add(1, Ordering::Relaxed) % QUEUE_WAIT_RING_LEN;
        self.samples[idx].store(wait_us, Ordering::Relaxed);
        self.count.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn percentiles_us(&self) -> (u64, u64) {
        let n = (self.count.load(Ordering::Relaxed) as usize).min(QUEUE_WAIT_RING_LEN);
        if n == 0 {
            return (0, 0);
        }
        let mut vals = Vec::with_capacity(n);
        for i in 0..n {
            vals.push(self.samples[i].load(Ordering::Relaxed));
        }
        vals.sort_unstable();
        let p50 = vals[n / 2];
        let p99_idx = ((n as f64) * 0.99).ceil() as usize;
        let p99 = vals[p99_idx.saturating_sub(1).min(n - 1)];
        (p50, p99)
    }
}
