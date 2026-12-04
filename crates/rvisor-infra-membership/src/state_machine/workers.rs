//! Worker lifecycle queries and state transitions for [`MembershipStateMachine`].

use std::time::{Duration, Instant};

use rvisor_protocol::{HostProbe, LeaseTerm, WorkerId};

use crate::codec::{put_u16, put_u32, put_u64, put_worker_record, put_worker_status};
use crate::types::{
    DepartureReason, Locality, MAX_LEASE_DURATION_MS, MembershipEvent, WorkerRecord, WorkerStatus,
    validate_tunnel_addr,
};

use super::{
    LeaseExpiryCandidate, LocalLeaseDeadline, MembershipStateMachine, REPLY_OK,
    encode_departed_reply, encode_invalid_reply, encode_not_found_reply, encode_stale_lease_reply,
};

fn encode_ok_worker_record_reply(rec: &WorkerRecord) -> Vec<u8> {
    let mut out = Vec::with_capacity(256);
    out.push(REPLY_OK);
    if let Err(e) = put_worker_record(&mut out, rec) {
        return encode_invalid_reply(&e.to_string());
    }
    out
}

impl MembershipStateMachine {
    pub fn worker_count(&self) -> usize {
        self.workers.len()
    }

    pub fn active_worker_count(&self) -> usize {
        self.workers
            .values()
            .filter(|w| w.status.is_active())
            .count()
    }

    pub fn get_worker(&self, worker_id: WorkerId) -> Option<&WorkerRecord> {
        self.workers.get(&worker_id)
    }

    pub fn get_worker_by_identity(&self, identity: &str) -> Option<&WorkerRecord> {
        let wid = self.identity_to_worker.get(identity)?;
        self.workers.get(wid)
    }

    /// Return workers in deterministic `WorkerId` order.
    pub fn list_workers(&self, include_departed: bool) -> Vec<WorkerRecord> {
        self.workers
            .values()
            .filter(|w| include_departed || !w.status.is_departed())
            .cloned()
            .collect()
    }

    /// Collect all non-departed workers whose local monotonic lease deadline has elapsed
    /// at monotonic timestamp `now`.
    pub fn expired_leases(&self, now: Instant) -> Vec<LeaseExpiryCandidate> {
        let mut expired = Vec::new();
        for (&worker_id, dl) in &self.local_deadlines {
            if now >= dl.expires_at
                && let Some(rec) = self.workers.get(&worker_id)
                && !rec.status.is_departed()
            {
                expired.push(LeaseExpiryCandidate {
                    worker_id,
                    lease_term: rec.lease_term,
                    expected_renewal_seq: rec.lease_renewal_seq,
                });
            }
        }
        expired.sort_unstable_by_key(|c| c.worker_id);
        expired
    }

    /// Return the remaining monotonic duration on `worker_id`'s local lease tracker, if live.
    pub fn local_lease_remaining(&self, worker_id: WorkerId, now: Instant) -> Option<Duration> {
        let dl = self.local_deadlines.get(&worker_id)?;
        Some(dl.expires_at.saturating_duration_since(now))
    }

    /// Return the remaining monotonic drain duration on `worker_id`'s local tracker, if draining.
    pub fn local_drain_remaining(&self, worker_id: WorkerId, now: Instant) -> Option<Duration> {
        let dl = self.local_deadlines.get(&worker_id)?;
        let drain_at = dl.drain_deadline_at?;
        Some(drain_at.saturating_duration_since(now))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn apply_join(
        &mut self,
        negotiated_protocol_version: u16,
        identity: String,
        listen_addr: String,
        tunnel_addr: String,
        probe: HostProbe,
        locality: Locality,
        lease_duration_ms: u64,
        fence_margin_ms: u64,
        tunnel_key: [u8; 32],
        telemetry_interval_ms: u32,
        now: Instant,
    ) -> Vec<u8> {
        if lease_duration_ms == 0
            || lease_duration_ms > MAX_LEASE_DURATION_MS
            || fence_margin_ms >= lease_duration_ms
        {
            return encode_invalid_reply("invalid lease_duration_ms or fence_margin_ms");
        }
        if let Err(msg) = validate_tunnel_addr(&tunnel_addr) {
            return encode_invalid_reply(msg);
        }
        let worker_id = if !identity.is_empty() {
            if let Some(&existing_wid) = self.identity_to_worker.get(&identity) {
                existing_wid
            } else {
                let wid = self.next_worker_id;
                self.next_worker_id += 1;
                self.identity_to_worker.insert(identity.clone(), wid);
                wid
            }
        } else {
            let wid = self.next_worker_id;
            self.next_worker_id += 1;
            wid
        };

        let lease_term = LeaseTerm(self.next_lease_term);
        self.next_lease_term += 1;

        let record = WorkerRecord {
            worker_id,
            identity,
            listen_addr,
            tunnel_addr,
            probe,
            locality,
            lease_term,
            lease_renewal_seq: 0,
            lease_duration_ms,
            fence_margin_ms,
            tunnel_key,
            telemetry_interval_ms,
            status: WorkerStatus::Active,
        };
        self.workers.insert(worker_id, record.clone());
        if let Some(expires_at) = now.checked_add(Duration::from_millis(lease_duration_ms)) {
            self.local_deadlines.insert(
                worker_id,
                LocalLeaseDeadline {
                    expires_at,
                    drain_deadline_at: None,
                },
            );
        }

        // Immediately push WorkerJoined to all subscribers (scheduler shards)
        // without waiting for any telemetry interval.
        self.publish_event(MembershipEvent::WorkerJoined(record.clone()));

        let mut out = Vec::with_capacity(256);
        out.push(REPLY_OK);
        put_u16(&mut out, negotiated_protocol_version);
        if let Err(e) = put_worker_record(&mut out, &record) {
            return encode_invalid_reply(&e.to_string());
        }
        out
    }

    pub(super) fn apply_renew_lease(
        &mut self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
        draining: bool,
        drain_until_ms: u64,
        now: Instant,
    ) -> Vec<u8> {
        let Some(rec) = self.workers.get_mut(&worker_id) else {
            return encode_not_found_reply(worker_id);
        };
        if rec.lease_term != lease_term {
            return encode_stale_lease_reply(worker_id, rec.lease_term, lease_term);
        }
        if let WorkerStatus::Departed { reason } = rec.status {
            return encode_departed_reply(worker_id, rec.lease_term, reason);
        }

        rec.lease_renewal_seq = rec.lease_renewal_seq.saturating_add(1);
        let mut emit_draining = None;
        let mut drain_deadline_at = self
            .local_deadlines
            .get(&worker_id)
            .and_then(|d| d.drain_deadline_at);

        if draining {
            let prev_status = rec.status;
            rec.status = WorkerStatus::Draining { drain_until_ms };
            drain_deadline_at = now.checked_add(Duration::from_millis(
                drain_until_ms.min(MAX_LEASE_DURATION_MS),
            ));
            if prev_status != rec.status {
                emit_draining = Some(drain_until_ms);
            }
        }

        let lease_duration_ms = rec.lease_duration_ms;
        let fence_margin_ms = rec.fence_margin_ms;
        let renewal_seq = rec.lease_renewal_seq;
        let status = rec.status;

        if let Some(expires_at) = now.checked_add(Duration::from_millis(lease_duration_ms)) {
            self.local_deadlines.insert(
                worker_id,
                LocalLeaseDeadline {
                    expires_at,
                    drain_deadline_at,
                },
            );
        }

        if let Some(until_ms) = emit_draining {
            self.publish_event(MembershipEvent::WorkerDraining {
                worker_id,
                lease_term,
                drain_until_ms: until_ms,
            });
        }

        let mut out = Vec::with_capacity(48);
        out.push(REPLY_OK);
        put_u64(&mut out, worker_id);
        put_u64(&mut out, lease_term.0);
        put_u64(&mut out, renewal_seq);
        put_u64(&mut out, lease_duration_ms);
        put_u64(&mut out, fence_margin_ms);
        put_worker_status(&mut out, status);
        out
    }

    pub(super) fn apply_mark_draining(
        &mut self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
        drain_until_ms: u64,
        now: Instant,
    ) -> Vec<u8> {
        let Some(rec) = self.workers.get_mut(&worker_id) else {
            return encode_not_found_reply(worker_id);
        };
        if rec.lease_term != lease_term {
            return encode_stale_lease_reply(worker_id, rec.lease_term, lease_term);
        }
        if let WorkerStatus::Departed { reason } = rec.status {
            return encode_departed_reply(worker_id, rec.lease_term, reason);
        }

        let prev_status = rec.status;
        rec.status = WorkerStatus::Draining { drain_until_ms };
        let cloned = rec.clone();

        if let Some(dl) = self.local_deadlines.get_mut(&worker_id) {
            dl.drain_deadline_at = now.checked_add(Duration::from_millis(
                drain_until_ms.min(MAX_LEASE_DURATION_MS),
            ));
        }

        if prev_status != cloned.status {
            self.publish_event(MembershipEvent::WorkerDraining {
                worker_id,
                lease_term,
                drain_until_ms,
            });
        }

        encode_ok_worker_record_reply(&cloned)
    }

    pub(super) fn apply_mark_cloud_terminated(
        &mut self,
        worker_id: WorkerId,
        expected_lease_term: Option<LeaseTerm>,
    ) -> Vec<u8> {
        let Some(rec) = self.workers.get_mut(&worker_id) else {
            return encode_not_found_reply(worker_id);
        };
        if let Some(exp) = expected_lease_term
            && rec.lease_term != exp
        {
            return encode_stale_lease_reply(worker_id, rec.lease_term, exp);
        }
        let already_departed = rec.status.is_departed();
        if !already_departed {
            rec.status = WorkerStatus::Departed {
                reason: DepartureReason::CloudTerminated,
            };
        }
        let cloned = rec.clone();
        self.local_deadlines.remove(&worker_id);

        if !already_departed {
            self.publish_event(MembershipEvent::WorkerDeparted {
                worker_id,
                lease_term: cloned.lease_term,
                reason: DepartureReason::CloudTerminated,
            });
        }

        encode_ok_worker_record_reply(&cloned)
    }

    pub(super) fn apply_mark_drain_completed(
        &mut self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
    ) -> Vec<u8> {
        let Some(rec) = self.workers.get_mut(&worker_id) else {
            return encode_not_found_reply(worker_id);
        };
        if rec.lease_term != lease_term {
            return encode_stale_lease_reply(worker_id, rec.lease_term, lease_term);
        }
        let already_departed = rec.status.is_departed();
        if !already_departed {
            rec.status = WorkerStatus::Departed {
                reason: DepartureReason::DrainCompleted,
            };
        }
        let cloned = rec.clone();
        self.local_deadlines.remove(&worker_id);

        if !already_departed {
            self.publish_event(MembershipEvent::WorkerDeparted {
                worker_id,
                lease_term: cloned.lease_term,
                reason: DepartureReason::DrainCompleted,
            });
        }

        encode_ok_worker_record_reply(&cloned)
    }

    pub(super) fn apply_expire_leases(&mut self, candidates: Vec<LeaseExpiryCandidate>) -> Vec<u8> {
        let mut departed_count = 0u32;
        let mut departures = Vec::new();
        for c in candidates {
            if let Some(rec) = self.workers.get_mut(&c.worker_id)
                && !rec.status.is_departed()
                && rec.lease_term == c.lease_term
                && rec.lease_renewal_seq == c.expected_renewal_seq
            {
                rec.status = WorkerStatus::Departed {
                    reason: DepartureReason::LeaseExpired,
                };
                let wid = rec.worker_id;
                let lt = rec.lease_term;
                self.local_deadlines.remove(&wid);
                departed_count += 1;
                departures.push(MembershipEvent::WorkerDeparted {
                    worker_id: wid,
                    lease_term: lt,
                    reason: DepartureReason::LeaseExpired,
                });
            }
        }
        if !departures.is_empty() {
            self.last_event_seq = self.events.publish_batch(departures);
        }
        let mut out = Vec::with_capacity(5);
        out.push(REPLY_OK);
        put_u32(&mut out, departed_count);
        out
    }

    pub(super) fn apply_mark_cordoned(
        &mut self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
    ) -> Vec<u8> {
        let Some(rec) = self.workers.get_mut(&worker_id) else {
            return encode_not_found_reply(worker_id);
        };
        if rec.lease_term != lease_term {
            return encode_stale_lease_reply(worker_id, rec.lease_term, lease_term);
        }
        match rec.status {
            WorkerStatus::Departed { reason } => {
                return encode_departed_reply(worker_id, rec.lease_term, reason);
            }
            WorkerStatus::Draining { .. } => {
                return encode_invalid_reply("cannot cordon a draining worker");
            }
            WorkerStatus::Cordoned => {}
            WorkerStatus::Active => {
                rec.status = WorkerStatus::Cordoned;
                self.publish_event(MembershipEvent::WorkerCordoned {
                    worker_id,
                    lease_term,
                });
            }
        }
        let cloned = self.workers[&worker_id].clone();
        encode_ok_worker_record_reply(&cloned)
    }

    pub(super) fn apply_uncordon_worker(
        &mut self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
    ) -> Vec<u8> {
        let Some(rec) = self.workers.get_mut(&worker_id) else {
            return encode_not_found_reply(worker_id);
        };
        if rec.lease_term != lease_term {
            return encode_stale_lease_reply(worker_id, rec.lease_term, lease_term);
        }
        match rec.status {
            WorkerStatus::Departed { reason } => {
                return encode_departed_reply(worker_id, rec.lease_term, reason);
            }
            WorkerStatus::Draining { .. } => {
                return encode_invalid_reply("cannot uncordon a draining worker");
            }
            WorkerStatus::Active => {}
            WorkerStatus::Cordoned => {
                rec.status = WorkerStatus::Active;
                self.publish_event(MembershipEvent::WorkerUncordoned {
                    worker_id,
                    lease_term,
                });
            }
        }
        let cloned = self.workers[&worker_id].clone();
        encode_ok_worker_record_reply(&cloned)
    }
}
