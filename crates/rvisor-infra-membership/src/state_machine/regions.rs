//! Replicated region health / blackout status queries and transitions.

use crate::codec::put_region_status_record;
use crate::types::{
    MembershipEvent, RegionState, RegionStatusEvent, RegionStatusRecord, validate_region_id,
    validate_region_reason,
};

use super::{
    MembershipStateMachine, REPLY_OK, encode_invalid_region_transition_reply, encode_invalid_reply,
    encode_region_epoch_conflict_reply,
};

impl MembershipStateMachine {
    /// Look up the replicated health / blackout status record for `region_id`.
    pub fn get_region_status(&self, region_id: &str) -> Option<&RegionStatusRecord> {
        self.regions.get(region_id)
    }

    /// Return all replicated region status records in deterministic `region_id` order.
    pub fn list_region_statuses(&self) -> Vec<RegionStatusRecord> {
        self.regions.values().cloned().collect()
    }

    /// Return `true` when no non-departed worker and no consensus group replica
    /// resides in `region_id` (used to verify region evacuation completeness).
    pub fn is_region_empty(&self, region_id: &str) -> bool {
        let has_worker = self
            .workers
            .values()
            .any(|w| !w.status.is_departed() && w.locality.region_id == region_id);
        if has_worker {
            return false;
        }
        let has_replica = self
            .groups
            .values()
            .any(|reps| reps.iter().any(|r| r.region_id == region_id));
        !has_replica
    }

    pub(super) fn apply_update_region_status(
        &mut self,
        region_id: String,
        state: RegionState,
        expected_epoch: Option<u64>,
        updated_at_unix_ms: u64,
        reason: String,
    ) -> Vec<u8> {
        if let Err(msg) = validate_region_id(&region_id) {
            return encode_invalid_reply(msg);
        }
        if let Err(msg) = validate_region_reason(&reason) {
            return encode_invalid_reply(msg);
        }

        let existing = self.regions.get(&region_id);
        let current_epoch = existing.map_or(0, |r| r.epoch);
        let previous_state = existing.map(|r| r.state);

        if let Some(exp) = expected_epoch
            && exp != current_epoch
        {
            return encode_region_epoch_conflict_reply(&region_id, current_epoch, exp);
        }

        if let Some(prev) = previous_state
            && !prev.can_transition_to(state)
        {
            return encode_invalid_region_transition_reply(&region_id, prev, state);
        }

        let new_epoch = current_epoch.saturating_add(1);
        let record = RegionStatusRecord {
            region_id: region_id.clone(),
            state,
            epoch: new_epoch,
            updated_at_unix_ms,
            reason: reason.clone(),
        };
        self.regions.insert(region_id.clone(), record.clone());

        self.publish_event(MembershipEvent::RegionStatusChanged(RegionStatusEvent {
            region_id,
            previous_state,
            state,
            epoch: new_epoch,
            updated_at_unix_ms,
            reason,
        }));

        let mut out = Vec::with_capacity(128);
        out.push(REPLY_OK);
        if let Err(e) = put_region_status_record(&mut out, &record) {
            return encode_invalid_reply(&e.to_string());
        }
        out
    }
}
