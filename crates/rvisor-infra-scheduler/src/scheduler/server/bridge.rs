//! Membership bridge sink connecting `MembershipWorkerBridge` to `SchedulerShared`.

use std::sync::Arc;
use std::time::Instant;

use rvisor_infra_membership::RegionStatusEvent;
use rvisor_protocol::{LeaseTerm, WorkerId};

use crate::membership_bridge::MembershipWorkerSink;
use crate::reservations::ReservationTracker;
use crate::table::{WorkerLocality, WorkerTable};

use super::super::session::arm_departure_sweep;
use super::super::shared::SchedulerShared;

pub(super) struct SchedulerBridgeSink {
    pub(super) shared: Arc<SchedulerShared>,
}

impl MembershipWorkerSink for SchedulerBridgeSink {
    fn with_tables(&self, f: &mut dyn FnMut(&mut WorkerTable, &mut ReservationTracker)) {
        let mut state = self.shared.lock_state();
        let state_ref = &mut *state;
        f(&mut state_ref.worker_table, &mut state_ref.reservations);
    }

    fn on_worker_synced(
        &self,
        record: &rvisor_infra_membership::WorkerRecord,
        locality: WorkerLocality,
        lease_expires_at: Instant,
    ) {
        let mut state = self.shared.lock_state();
        if let Some(worker) = state.workers.get_mut(&record.worker_id)
            && worker.lease_term <= record.lease_term
        {
            worker.locality = locality;
            if record.status.is_draining() {
                worker.draining = true;
            }
            if !worker.lease_reap_signaled && lease_expires_at > worker.lease_expires_at {
                worker.lease_expires_at = lease_expires_at;
                let lease_term = worker.lease_term;
                state.extend_session_lease(record.worker_id, lease_term, lease_expires_at);
            }
        }
    }

    fn on_worker_draining(&self, worker_id: WorkerId, lease_term: LeaseTerm) {
        let mut state = self.shared.lock_state();
        if let Some(worker) = state.workers.get_mut(&worker_id)
            && worker.lease_term <= lease_term
        {
            worker.draining = true;
        }
    }

    fn on_worker_departed(&self, worker_id: WorkerId, lease_term: LeaseTerm) {
        let (removed, old_outbound, rpcs) = {
            let mut state = self.shared.lock_state();
            if state
                .workers
                .get(&worker_id)
                .is_some_and(|w| w.lease_term <= lease_term)
            {
                let entry = state.workers.remove(&worker_id).expect("checked above");
                let rpcs = state.drain_rpcs_for_session(worker_id, entry.lease_term);
                let session = (entry.lease_term, entry.lease_expires_at);
                (Some(session), Some(entry.outbound), Some(rpcs))
            } else {
                (None, None, None)
            }
        };
        if let Some(outbound) = old_outbound {
            outbound.shutdown();
        }
        if let Some(rpcs) = rpcs {
            rpcs.notify_all();
        }
        if let Some((session_term, lease_expires_at)) = removed
            && !self.shared.is_shutdown()
        {
            let _ = self.shared.log.unregister_worker(worker_id);
            arm_departure_sweep(&self.shared, worker_id, session_term, lease_expires_at);
        }
    }

    fn on_region_status_changed(&self, event: &RegionStatusEvent) {
        let applied = {
            let mut state = self.shared.lock_state();
            state
                .blackout_coordinator
                .as_mut()
                .is_some_and(|coord| coord.apply_event(event))
        };
        if applied {
            self.shared.placement_cv.notify_all();
        }
    }

    fn notify_change(&self) {
        self.shared.placement_cv.notify_all();
    }
}
