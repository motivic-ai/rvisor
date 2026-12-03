//! Durable write-once `Future` primitive with separate `read_token` (`handle`) and `write_token`
//! (`control`) capabilities, blocking `await`, and at-least-once fanout notifications.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use rvisor_blob::BlobId;

use crate::catalog::{BlobSpiller, StoredValue};
use crate::error::DataError;
use crate::proto::{BinReader, BinWriter, FutureAwaitResp, FutureSubscribeResp};
use crate::ring::MAX_LONG_POLL_WAIT_MS;
use crate::util::FastBuildHasher;

/// Result of validating a `FutureSubscribe` registration without mutating state.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum FutureSubscribePlan {
    Existing { delivery_id: u64, acked: bool },
    New { delivery_id: u64 },
}

#[derive(Clone, Debug)]
struct Resolution {
    #[allow(dead_code)]
    resolved_at_ms: u64,
    is_error: bool,
    error_code: u32,
    payload: StoredValue,
}

#[derive(Clone, Debug)]
struct SubscriberState {
    delivery_id: u64,
    acked: bool,
}

struct FutureInner {
    read_token: u128,
    write_token: u128,
    resolution: Option<Resolution>,
    next_delivery_id: u64,
    subscribers: HashMap<String, SubscriberState, FastBuildHasher>,
    delivery_to_sub: HashMap<u64, String, FastBuildHasher>,
    waiters: usize,
    closed: bool,
}

/// Thread-safe write-once Future cell with capability tokens and at-least-once fanout delivery.
pub struct FutureObject {
    inner: Mutex<FutureInner>,
    cv: Condvar,
}

impl std::fmt::Debug for FutureObject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("FutureObject")
            .field("resolved", &g.resolution.is_some())
            .field("subscribers", &g.subscribers.len())
            .finish()
    }
}

impl FutureObject {
    pub fn new(read_token: u128, write_token: u128) -> Self {
        Self {
            inner: Mutex::new(FutureInner {
                read_token,
                write_token,
                resolution: None,
                next_delivery_id: 1,
                subscribers: HashMap::with_hasher(FastBuildHasher::new()),
                delivery_to_sub: HashMap::with_hasher(FastBuildHasher::new()),
                waiters: 0,
                closed: false,
            }),
            cv: Condvar::new(),
        }
    }

    pub fn tokens(&self) -> (u128, u128) {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        (g.read_token, g.write_token)
    }

    pub fn close_and_wake(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.closed = true;
        self.cv.notify_all();
    }

    pub fn wake_waiters(&self) {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.waiters > 0 {
            self.cv.notify_all();
        }
    }

    /// Collect any live spilled [`BlobId`] held by this future's resolved payload (GC root).
    pub fn collect_live_blobs(&self, out: &mut HashSet<BlobId>) {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref res) = g.resolution
            && let Some(id) = res.payload.blob_id()
        {
            out.insert(id);
        }
    }

    /// Validate `write_token` and unresolved status WITHOUT mutating state or waking waiters
    /// (caller commits WAL first, then calls [`Self::commit_resolve`]).
    pub fn validate_resolve(&self, write_token: u128) -> Result<(), DataError> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if write_token != g.write_token {
            return Err(DataError::Unauthorized(
                "invalid write_token for FutureResolve".into(),
            ));
        }
        if g.resolution.is_some() {
            return Err(DataError::FutureAlreadyResolved(
                "future has already been resolved".into(),
            ));
        }
        Ok(())
    }

    /// Apply a WAL-committed resolution and wake all blocked `await` / `subscribe` waiters.
    pub fn commit_resolve(
        &self,
        resolved_at_ms: u64,
        is_error: bool,
        error_code: u32,
        payload: StoredValue,
    ) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.resolution.is_none() {
            g.resolution = Some(Resolution {
                resolved_at_ms,
                is_error,
                error_code,
                payload,
            });
            self.cv.notify_all();
        }
    }

    /// Resolve the future (first write wins; requires exact `write_token`).
    pub fn resolve(
        &self,
        write_token: u128,
        is_error: bool,
        error_code: u32,
        payload: StoredValue,
        now_ms: u64,
    ) -> Result<u64, DataError> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if write_token != g.write_token {
            return Err(DataError::Unauthorized(
                "invalid write_token for FutureResolve".into(),
            ));
        }
        if g.resolution.is_some() {
            return Err(DataError::FutureAlreadyResolved(
                "future has already been resolved".into(),
            ));
        }
        g.resolution = Some(Resolution {
            resolved_at_ms: now_ms,
            is_error,
            error_code,
            payload,
        });
        self.cv.notify_all();
        Ok(now_ms)
    }

    /// Apply a replayed resolution from WAL / quorum replication.
    pub fn replay_resolve(
        &self,
        resolved_at_ms: u64,
        is_error: bool,
        error_code: u32,
        payload: StoredValue,
    ) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.resolution.is_none() {
            g.resolution = Some(Resolution {
                resolved_at_ms,
                is_error,
                error_code,
                payload,
            });
            self.cv.notify_all();
        }
    }

    /// Block up to `wait_ms` until resolved (requires exact `read_token`).
    pub fn await_result(
        &self,
        read_token: u128,
        wait_ms: u32,
        spiller: &BlobSpiller,
        shutdown: &AtomicBool,
        cancel: Option<&AtomicBool>,
    ) -> Result<FutureAwaitResp, DataError> {
        let clamped_wait = wait_ms.min(MAX_LONG_POLL_WAIT_MS);
        let deadline = if clamped_wait == 0 {
            None
        } else {
            Instant::now().checked_add(Duration::from_millis(u64::from(clamped_wait)))
        };

        let resolution = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if read_token != g.read_token {
                return Err(DataError::Unauthorized(
                    "invalid read_token for FutureAwait".into(),
                ));
            }
            loop {
                if let Some(ref res) = g.resolution {
                    break Some(res.clone());
                }
                if g.closed || shutdown.load(Ordering::Relaxed) {
                    break None;
                }
                if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                    return Err(DataError::Cancelled("future await cancelled".into()));
                }
                let Some(dl) = deadline else {
                    break None;
                };
                let now = Instant::now();
                if now >= dl {
                    break None;
                }
                g.waiters += 1;
                let (next_g, _) = self
                    .cv
                    .wait_timeout(g, dl.saturating_duration_since(now))
                    .unwrap_or_else(|e| e.into_inner());
                g = next_g;
                g.waiters -= 1;
            }
        };

        match resolution {
            Some(res) => Ok(FutureAwaitResp {
                resolved: true,
                is_error: res.is_error,
                error_code: res.error_code,
                payload: spiller.resolve_to_vec(&res.payload)?,
            }),
            None => Ok(FutureAwaitResp {
                resolved: false,
                is_error: false,
                error_code: 0,
                payload: Vec::new(),
            }),
        }
    }

    /// Plan a subscriber registration WITHOUT mutating state (caller commits WAL first when
    /// `FutureSubscribePlan::New` is returned, then calls [`Self::commit_subscriber`]).
    pub fn plan_subscriber(
        &self,
        read_token: u128,
        subscriber_id: &str,
    ) -> Result<FutureSubscribePlan, DataError> {
        if subscriber_id.is_empty() {
            return Err(DataError::InvalidArgument(
                "subscriber_id cannot be empty".into(),
            ));
        }
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if read_token != g.read_token {
            return Err(DataError::Unauthorized(
                "invalid read_token for FutureSubscribe".into(),
            ));
        }
        if let Some(sub) = g.subscribers.get(subscriber_id) {
            return Ok(FutureSubscribePlan::Existing {
                delivery_id: sub.delivery_id,
                acked: sub.acked,
            });
        }
        Ok(FutureSubscribePlan::New {
            delivery_id: g.next_delivery_id,
        })
    }

    /// Commit a WAL-persisted subscriber registration.
    pub fn commit_subscriber(
        &self,
        subscriber_id: String,
        delivery_id: u64,
    ) -> Result<(), DataError> {
        self.replay_subscriber(subscriber_id, delivery_id)
    }

    /// Register `subscriber_id` for at-least-once delivery (requires `read_token`).
    ///
    /// Returns `(newly_registered, delivery_id, already_acked)` so the caller can durably persist
    /// new subscriber registrations to the WAL before awaiting delivery.
    pub fn register_subscriber(
        &self,
        read_token: u128,
        subscriber_id: &str,
    ) -> Result<(bool, u64, bool), DataError> {
        if subscriber_id.is_empty() {
            return Err(DataError::InvalidArgument(
                "subscriber_id cannot be empty".into(),
            ));
        }
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if read_token != g.read_token {
            return Err(DataError::Unauthorized(
                "invalid read_token for FutureSubscribe".into(),
            ));
        }
        if let Some(sub) = g.subscribers.get(subscriber_id) {
            return Ok((false, sub.delivery_id, sub.acked));
        }
        let did = g.next_delivery_id;
        g.next_delivery_id += 1;
        g.subscribers.insert(
            subscriber_id.to_owned(),
            SubscriberState {
                delivery_id: did,
                acked: false,
            },
        );
        g.delivery_to_sub.insert(did, subscriber_id.to_owned());
        Ok((true, did, false))
    }

    /// Replay a durable subscriber registration from WAL / quorum replication.
    pub fn replay_subscriber(
        &self,
        subscriber_id: String,
        delivery_id: u64,
    ) -> Result<(), DataError> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if delivery_id >= g.next_delivery_id {
            g.next_delivery_id = delivery_id
                .checked_add(1)
                .ok_or_else(|| DataError::InvalidArgument("delivery ID has no successor".into()))?;
        }
        g.subscribers
            .entry(subscriber_id.clone())
            .or_insert(SubscriberState {
                delivery_id,
                acked: false,
            });
        g.delivery_to_sub.insert(delivery_id, subscriber_id);
        Ok(())
    }

    /// Wait up to `wait_ms` for a registered subscriber to receive an unacked delivery.
    pub fn wait_delivery(
        &self,
        subscriber_id: &str,
        delivery_id: u64,
        wait_ms: u32,
        spiller: &BlobSpiller,
        shutdown: &AtomicBool,
        cancel: Option<&AtomicBool>,
    ) -> Result<FutureSubscribeResp, DataError> {
        let clamped_wait = wait_ms.min(MAX_LONG_POLL_WAIT_MS);
        let deadline = if clamped_wait == 0 {
            None
        } else {
            Instant::now().checked_add(Duration::from_millis(u64::from(clamped_wait)))
        };

        let resolution = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if g.subscribers.get(subscriber_id).is_some_and(|s| s.acked) {
                    return Ok(FutureSubscribeResp {
                        delivered: false,
                        delivery_id: 0,
                        is_error: false,
                        error_code: 0,
                        payload: Vec::new(),
                    });
                }
                if let Some(ref res) = g.resolution {
                    break Some(res.clone());
                }
                if g.closed || shutdown.load(Ordering::Relaxed) {
                    break None;
                }
                if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                    return Err(DataError::Cancelled("future subscribe cancelled".into()));
                }
                let Some(dl) = deadline else {
                    break None;
                };
                let now = Instant::now();
                if now >= dl {
                    break None;
                }
                g.waiters += 1;
                let (next_g, _) = self
                    .cv
                    .wait_timeout(g, dl.saturating_duration_since(now))
                    .unwrap_or_else(|e| e.into_inner());
                g = next_g;
                g.waiters -= 1;
            }
        };

        match resolution {
            Some(res) => Ok(FutureSubscribeResp {
                delivered: true,
                delivery_id,
                is_error: res.is_error,
                error_code: res.error_code,
                payload: spiller.resolve_to_vec(&res.payload)?,
            }),
            None => Ok(FutureSubscribeResp {
                delivered: false,
                delivery_id: 0,
                is_error: false,
                error_code: 0,
                payload: Vec::new(),
            }),
        }
    }

    /// Check whether `delivery_id` is currently unacknowledged WITHOUT mutating state.
    pub fn can_ack_notification(&self, delivery_id: u64) -> bool {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(sub_id) = g.delivery_to_sub.get(&delivery_id) else {
            return false;
        };
        g.subscribers.get(sub_id).is_some_and(|s| !s.acked)
    }

    /// Acknowledge a delivered notification so it will no longer be redelivered.
    pub fn ack_notification(&self, delivery_id: u64) -> bool {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(sub_id) = g.delivery_to_sub.get(&delivery_id).cloned() else {
            return false;
        };
        if let Some(sub) = g.subscribers.get_mut(&sub_id)
            && !sub.acked
        {
            sub.acked = true;
            return true;
        }
        false
    }

    /// Estimate the serialized byte size produced by [`Self::encode_snapshot`].
    pub fn estimated_snapshot_bytes(&self) -> usize {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut total = 45usize; // read_token(16) + write_token(16) + next_delivery_id(8) + resolved(1) + subs_len(4)
        if let Some(res) = &g.resolution {
            total = total
                .saturating_add(18)
                .saturating_add(res.payload.byte_len());
        }
        for sub_id in g.subscribers.keys() {
            total = total.saturating_add(13).saturating_add(sub_id.len());
        }
        total
    }

    /// Capture a point-in-time frozen snapshot with O(1) `Arc::clone` on any resolved payload so
    /// serialization can run off the Raft actor thread.
    pub fn capture_snapshot(&self) -> FrozenFuture {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut estimated_bytes = 45usize;
        let resolution = g.resolution.as_ref().map(|res| {
            estimated_bytes = estimated_bytes
                .saturating_add(18)
                .saturating_add(res.payload.byte_len());
            FrozenResolution {
                resolved_at_ms: res.resolved_at_ms,
                is_error: res.is_error,
                error_code: res.error_code,
                payload: res.payload.clone(),
            }
        });
        let mut subscribers = Vec::with_capacity(g.subscribers.len());
        for (sub_id, st) in &g.subscribers {
            estimated_bytes = estimated_bytes
                .saturating_add(13)
                .saturating_add(sub_id.len());
            subscribers.push((sub_id.clone(), st.delivery_id, st.acked));
        }
        FrozenFuture {
            read_token: g.read_token,
            write_token: g.write_token,
            next_delivery_id: g.next_delivery_id,
            resolution,
            subscribers,
            estimated_bytes,
        }
    }

    /// Encode canonical self-contained binary state for Raft snapshotting.
    pub fn encode_snapshot(
        &self,
        spiller: &BlobSpiller,
        w: &mut BinWriter,
    ) -> Result<(), DataError> {
        self.capture_snapshot().encode(spiller, w)
    }

    /// Restore future state from a snapshot produced by [`Self::encode_snapshot`].
    pub fn restore_snapshot(
        &self,
        spiller: &BlobSpiller,
        r: &mut BinReader<'_>,
    ) -> Result<(), DataError> {
        let read_token = r.read_u128()?;
        let write_token = r.read_u128()?;
        let next_delivery_id = r.read_u64()?;
        let resolved = r.read_bool_u8("resolved")?;
        let resolution = if resolved {
            let resolved_at_ms = r.read_u64()?;
            let is_error = r.read_bool_u8("is_error")?;
            let error_code = r.read_u32()?;
            let payload = spiller.decode_wal_value(r)?;
            Some(Resolution {
                resolved_at_ms,
                is_error,
                error_code,
                payload,
            })
        } else {
            None
        };
        let sub_count = r.read_checked_count(13)?;
        let mut subscribers = HashMap::with_capacity_and_hasher(sub_count, FastBuildHasher::new());
        let mut delivery_to_sub =
            HashMap::with_capacity_and_hasher(sub_count, FastBuildHasher::new());
        for _ in 0..sub_count {
            let sub_id = r.read_string()?;
            let delivery_id = r.read_u64()?;
            let acked = r.read_bool_u8("acked")?;
            delivery_to_sub.insert(delivery_id, sub_id.clone());
            subscribers.insert(sub_id, SubscriberState { delivery_id, acked });
        }

        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.read_token = read_token;
        g.write_token = write_token;
        g.next_delivery_id = next_delivery_id;
        g.resolution = resolution;
        g.subscribers = subscribers;
        g.delivery_to_sub = delivery_to_sub;
        if g.resolution.is_some() && g.waiters > 0 {
            self.cv.notify_all();
        }
        Ok(())
    }
}

struct FrozenResolution {
    resolved_at_ms: u64,
    is_error: bool,
    error_code: u32,
    payload: StoredValue,
}

/// Point-in-time frozen snapshot of a [`FutureObject`] captured with O(1) `Arc::clone` on any
/// resolved payload so serialization can execute off the Raft actor thread.
pub struct FrozenFuture {
    read_token: u128,
    write_token: u128,
    next_delivery_id: u64,
    resolution: Option<FrozenResolution>,
    subscribers: Vec<(String, u64, bool)>,
    estimated_bytes: usize,
}

impl FrozenFuture {
    /// Estimated serialized byte length of this frozen future snapshot.
    #[inline]
    pub fn estimated_bytes(&self) -> usize {
        self.estimated_bytes
    }

    /// Encode this frozen future into the canonical `RVDS` v3 future body format.
    pub fn encode(mut self, spiller: &BlobSpiller, w: &mut BinWriter) -> Result<(), DataError> {
        w.write_u128(self.read_token);
        w.write_u128(self.write_token);
        w.write_u64(self.next_delivery_id);
        match &self.resolution {
            Some(res) => {
                w.write_u8(1);
                w.write_u64(res.resolved_at_ms);
                w.write_u8(u8::from(res.is_error));
                w.write_u32(res.error_code);
                spiller.encode_wal_value(&res.payload, true, w)?;
            }
            None => {
                w.write_u8(0);
            }
        }
        self.subscribers.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        w.write_u32(self.subscribers.len() as u32);
        for (sub_id, delivery_id, acked) in &self.subscribers {
            w.write_str(sub_id);
            w.write_u64(*delivery_id);
            w.write_u8(u8::from(*acked));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::thread;

    use rvisor_blob::MemoryStore;

    use super::*;
    use crate::catalog::DEFAULT_BLOB_SPILL_THRESHOLD;

    enum Waiter {
        Await,
        Subscriber,
    }

    fn assert_wakes(waiter: Waiter, resolve: fn(&FutureObject, StoredValue)) {
        let future = FutureObject::new(1, 2);
        let spiller = BlobSpiller::new(Arc::new(MemoryStore::new()), DEFAULT_BLOB_SPILL_THRESHOLD);
        let shutdown = AtomicBool::new(false);
        let limit = Duration::from_secs(5);
        thread::scope(|scope| {
            let before_spawn = Instant::now();
            let return_by = before_spawn + Duration::from_secs(10);
            let handle = scope.spawn(|| {
                let payload = match waiter {
                    Waiter::Await => {
                        future
                            .await_result(1, 30_000, &spiller, &shutdown, None)
                            .unwrap()
                            .payload
                    }
                    Waiter::Subscriber => {
                        let (_, id, _) = future.register_subscriber(1, "subscriber").unwrap();
                        future
                            .wait_delivery("subscriber", id, 30_000, &spiller, &shutdown, None)
                            .unwrap()
                            .payload
                    }
                };
                (payload, Instant::now())
            });

            let park_by = Instant::now() + limit;
            let parked = loop {
                // Acquiring this lock observes the count after wait_timeout released the lock.
                if future.inner.lock().unwrap().waiters == 1 {
                    break true;
                }
                if Instant::now() >= park_by {
                    break false;
                }
                thread::sleep(Duration::from_millis(1));
            };
            let start = Instant::now();
            if parked {
                resolve(&future, StoredValue::from_slice(b"ready"));
            } else {
                future.close_and_wake();
            }
            let (payload, returned) = handle.join().unwrap();
            assert!(
                returned <= return_by,
                "inconclusive schedule: waiter returned {:?} after the pre-spawn timestamp (limit 10s)",
                returned.duration_since(before_spawn)
            );
            assert!(parked, "waiter did not park within {limit:?}");
            assert_eq!(payload, b"ready");
            let elapsed = returned.duration_since(start);
            assert!(elapsed <= limit, "waiter returned after {elapsed:?}");
        });
    }

    fn resolve(future: &FutureObject, payload: StoredValue) {
        future.resolve(2, false, 0, payload, 1).unwrap();
    }

    fn commit(future: &FutureObject, payload: StoredValue) {
        future.commit_resolve(1, false, 0, payload);
    }

    fn replay(future: &FutureObject, payload: StoredValue) {
        future.replay_resolve(1, false, 0, payload);
    }

    #[test]
    fn resolve_wakes_parked_await() {
        assert_wakes(Waiter::Await, resolve);
    }

    #[test]
    fn resolve_wakes_parked_subscriber() {
        assert_wakes(Waiter::Subscriber, resolve);
    }

    #[test]
    fn commit_resolve_wakes_parked_await() {
        assert_wakes(Waiter::Await, commit);
    }

    #[test]
    fn commit_resolve_wakes_parked_subscriber() {
        assert_wakes(Waiter::Subscriber, commit);
    }

    #[test]
    fn replay_resolve_wakes_parked_await() {
        assert_wakes(Waiter::Await, replay);
    }

    #[test]
    fn replay_resolve_wakes_parked_subscriber() {
        assert_wakes(Waiter::Subscriber, replay);
    }
}
