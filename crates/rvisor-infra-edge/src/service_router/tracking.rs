use std::collections::HashMap;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll};

use bytes::Bytes;
use hyper::body::{Body, Frame, Incoming, SizeHint};
use hyper::client::conn::http1 as h1_client;
use rvisor_protocol::JobId;
use tokio::sync::Notify;

use crate::proxy_tier::InFlightLease;

use super::async_util::DrainCancelToken;
use super::config::RouterError;
use super::upstream_pool::{ReplicaKey, UpstreamPool};

pub(super) struct ActiveItem {
    pub(super) replica_id: JobId,
    pub(super) cancel: Arc<DrainCancelToken>,
}

pub(super) struct ActiveRegistry {
    next_id: AtomicU64,
    pub(super) items: Mutex<HashMap<u64, ActiveItem>>,
    pub(super) cv: Condvar,
    pub(super) notify: Notify,
}

impl ActiveRegistry {
    pub(super) fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            items: Mutex::new(HashMap::new()),
            cv: Condvar::new(),
            notify: Notify::new(),
        }
    }

    pub(super) fn register(
        self: &Arc<Self>,
        replica_id: JobId,
    ) -> (ActiveItemGuard, Arc<DrainCancelToken>) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let cancel = Arc::new(DrainCancelToken::new());
        self.items.lock().unwrap().insert(
            id,
            ActiveItem {
                replica_id,
                cancel: Arc::clone(&cancel),
            },
        );
        (
            ActiveItemGuard {
                id,
                registry: Arc::clone(self),
            },
            cancel,
        )
    }

    pub(super) fn total_count(&self) -> usize {
        self.items.lock().unwrap().len()
    }

    pub(super) fn count_for_replica(&self, replica_id: JobId) -> usize {
        self.items
            .lock()
            .unwrap()
            .values()
            .filter(|i| i.replica_id == replica_id)
            .count()
    }

    pub(super) fn cancel_replica(&self, replica_id: JobId) -> usize {
        let map = self.items.lock().unwrap();
        let mut count = 0usize;
        for item in map.values() {
            if item.replica_id == replica_id {
                item.cancel.cancel();
                count += 1;
            }
        }
        count
    }

    pub(super) fn cancel_all(&self) -> usize {
        let map = self.items.lock().unwrap();
        let mut count = 0usize;
        for item in map.values() {
            item.cancel.cancel();
            count += 1;
        }
        count
    }
}

pub(super) struct ActiveItemGuard {
    id: u64,
    registry: Arc<ActiveRegistry>,
}

impl Drop for ActiveItemGuard {
    fn drop(&mut self) {
        self.registry.items.lock().unwrap().remove(&self.id);
        self.registry.cv.notify_all();
        self.registry.notify.notify_waiters();
    }
}

/// Streaming response body holding the replica's RAII [`InFlightLease`] and [`ActiveItemGuard`]
/// across the ENTIRE response lifetime (including SSE / gRPC / HTTP/2 streaming), without
/// buffering the body and with immediate wakeup on replica or router drain cancellation.
pub(super) struct TrackedStreamBody {
    pub(super) inner: Incoming,
    pub(super) _lease: InFlightLease,
    pub(super) _item_guard: ActiveItemGuard,
    pub(super) cancel: Arc<DrainCancelToken>,
    pub(super) h1_return: Option<(
        ReplicaKey,
        h1_client::SendRequest<Incoming>,
        Arc<UpstreamPool>,
    )>,
}

impl Drop for TrackedStreamBody {
    fn drop(&mut self) {
        if let Some((key, sender, pool)) = self.h1_return.take()
            && self.inner.is_end_stream()
            && !self.cancel.is_cancelled()
        {
            pool.return_h1(key, sender);
        }
    }
}

impl Body for TrackedStreamBody {
    type Data = Bytes;
    type Error = RouterError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        if self.cancel.is_cancelled() {
            self.h1_return = None;
            return Poll::Ready(Some(Err(io::Error::new(
                io::ErrorKind::ConnectionReset,
                "stream cancelled by drain timeout",
            )
            .into())));
        }

        match Pin::new(&mut self.inner).poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => Poll::Ready(Some(Ok(frame))),
            Poll::Ready(Some(Err(err))) => {
                self.h1_return = None;
                Poll::Ready(Some(Err(Box::new(err))))
            }
            Poll::Ready(None) => {
                if let Some((key, sender, pool)) = self.h1_return.take() {
                    pool.return_h1(key, sender);
                }
                Poll::Ready(None)
            }
            Poll::Pending => {
                self.cancel.register_waker(cx.waker());
                if self.cancel.is_cancelled() {
                    self.h1_return = None;
                    return Poll::Ready(Some(Err(io::Error::new(
                        io::ErrorKind::ConnectionReset,
                        "stream cancelled by drain timeout",
                    )
                    .into())));
                }
                Poll::Pending
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

pub(super) enum RouterBody {
    Static(Option<Bytes>),
    Stream(Box<TrackedStreamBody>),
}

impl RouterBody {
    pub(super) fn from_static(bytes: &'static [u8]) -> Self {
        if bytes.is_empty() {
            Self::Static(None)
        } else {
            Self::Static(Some(Bytes::from_static(bytes)))
        }
    }

    pub(super) fn empty() -> Self {
        Self::Static(None)
    }
}

impl Body for RouterBody {
    type Data = Bytes;
    type Error = RouterError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match &mut *self {
            Self::Static(opt) => Poll::Ready(opt.take().map(|b| Ok(Frame::data(b)))),
            Self::Stream(stream) => Pin::new(stream.as_mut()).poll_frame(cx),
        }
    }

    fn is_end_stream(&self) -> bool {
        match self {
            Self::Static(opt) => opt.is_none(),
            Self::Stream(stream) => stream.is_end_stream(),
        }
    }

    fn size_hint(&self) -> SizeHint {
        match self {
            Self::Static(Some(b)) => SizeHint::with_exact(b.len() as u64),
            Self::Static(None) => SizeHint::with_exact(0),
            Self::Stream(stream) => stream.size_hint(),
        }
    }
}
