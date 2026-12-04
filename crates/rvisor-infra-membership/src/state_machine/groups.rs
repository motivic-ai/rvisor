//! Consensus group-to-replica-set directory queries and transitions.

use std::collections::HashSet;

use crate::types::{GroupId, MAX_GROUP_REPLICAS, MembershipEvent, ReplicaEndpoint};

use super::{MembershipStateMachine, REPLY_OK, encode_invalid_reply};

impl MembershipStateMachine {
    /// Look up the registered replica endpoints for consensus group `group_id`.
    pub fn get_group_replicas(&self, group_id: GroupId) -> Option<&[ReplicaEndpoint]> {
        self.groups.get(&group_id).map(Vec::as_slice)
    }

    /// Return all registered group-to-replica-set entries in deterministic order.
    pub fn list_groups(&self) -> Vec<(GroupId, Vec<ReplicaEndpoint>)> {
        self.groups
            .iter()
            .map(|(&gid, reps)| (gid, reps.clone()))
            .collect()
    }

    pub(super) fn apply_set_group_replicas(
        &mut self,
        group_id: GroupId,
        replicas: Vec<ReplicaEndpoint>,
    ) -> Vec<u8> {
        if let Err(msg) = validate_replicas(&replicas) {
            return encode_invalid_reply(msg);
        }
        if replicas.is_empty() {
            self.groups.remove(&group_id);
        } else {
            self.groups.insert(group_id, replicas.clone());
        }
        self.publish_event(MembershipEvent::GroupReplicasUpdated { group_id, replicas });
        vec![REPLY_OK]
    }
}

pub(crate) fn validate_replicas(replicas: &[ReplicaEndpoint]) -> Result<(), &'static str> {
    if replicas.len() > MAX_GROUP_REPLICAS {
        return Err("group replica count exceeds maximum");
    }
    let mut seen = HashSet::with_capacity(replicas.len());
    for ep in replicas {
        if ep.node_id == 0 {
            return Err("replica node_id must be >= 1");
        }
        if !seen.insert(ep.node_id) {
            return Err("duplicate replica node_id in group directory");
        }
    }
    Ok(())
}
