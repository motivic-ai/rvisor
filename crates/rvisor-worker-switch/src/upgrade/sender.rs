//! Active switch side of two-phase live self-upgrade (Phase 1 prepare + Phase 2 commit).

use std::os::fd::AsFd;

use rvisor_ring::send_all_fds;

use crate::switch::Switch;

use super::wire::{
    MAX_DEDICATED_IPS_PER_SANDBOX, MAX_EGRESS_BLOCKS_PER_SANDBOX, MAX_STATE_TOKEN_LEN,
    MAX_UPGRADE_SANDBOXES, MSG_PHASE1_PREPARE, MSG_PHASE2_COMMIT, seal_envelope, write_bytes,
    write_egress_policy, write_ip_addr, write_job_id, write_location_entries, write_mesh_names,
    write_mesh_set,
};
use super::{SwitchUpgradeError, UpgradeCommitSummary, UpgradePrepareSummary};

impl Switch {
    /// **Phase 1 (active switch live):** Snapshot all registered sandboxes, their sealed
    /// policy/DNS state, and fresh location cache entries, authenticate them with HMAC-SHA256
    /// using `config.policy_token_key`, and transfer them plus cloned read-only
    /// [`crate::SharedMemNicPort`] descriptors (`SCM_RIGHTS`) to a standby switch over `sock`.
    ///
    /// The active switch remains live and continues forwarding frames throughout Phase 1.
    /// If the standby aborts or drops, shared memory is completely untouched.
    pub fn send_upgrade_prepare(
        &self,
        sock: impl AsFd,
    ) -> Result<UpgradePrepareSummary, SwitchUpgradeError> {
        let sock = sock.as_fd();
        let snap = self.snapshot_for_upgrade();
        if snap.sandboxes.len() > MAX_UPGRADE_SANDBOXES {
            return Err(SwitchUpgradeError::InvalidWire(
                "sandbox count exceeds upgrade bound",
            ));
        }

        let tunnel_fd = self.tunnel_handover_socket();
        let mut body = Vec::new();
        body.push(u8::from(tunnel_fd.is_some()));
        body.extend_from_slice(&(snap.sandboxes.len() as u32).to_le_bytes());

        let mut shm_port_count = 0usize;
        for sb in &snap.sandboxes {
            if sb.egress_blocks.len() > MAX_EGRESS_BLOCKS_PER_SANDBOX {
                return Err(SwitchUpgradeError::InvalidWire(
                    "egress_blocks count exceeds upgrade bound",
                ));
            }
            if sb.dedicated_ingress_ips.len() > MAX_DEDICATED_IPS_PER_SANDBOX {
                return Err(SwitchUpgradeError::InvalidWire(
                    "dedicated_ingress_ips count exceeds upgrade bound",
                ));
            }

            write_job_id(&mut body, sb.job_id);
            body.extend_from_slice(&sb.registration_gen.to_le_bytes());
            body.extend_from_slice(&sb.tenant_id.to_le_bytes());
            body.extend_from_slice(&sb.environment_id.to_le_bytes());
            body.extend_from_slice(&sb.network_id.to_le_bytes());
            write_mesh_set(&mut body, sb.mesh_ids);
            write_mesh_names(&mut body, sb.mesh_ids, &sb.mesh_names)?;
            body.extend_from_slice(&sb.epoch.0.to_le_bytes());
            body.extend_from_slice(&sb.remaining_lease_ms.to_le_bytes());

            body.extend_from_slice(&(sb.egress_blocks.len() as u32).to_le_bytes());
            for blk in &sb.egress_blocks {
                body.extend_from_slice(&blk.region_id.to_le_bytes());
                body.extend_from_slice(&blk.public_ipv4.octets());
                body.extend_from_slice(&blk.port_base.to_le_bytes());
                body.extend_from_slice(&blk.port_len.to_le_bytes());
            }

            body.extend_from_slice(&(sb.dedicated_ingress_ips.len() as u32).to_le_bytes());
            for dip in &sb.dedicated_ingress_ips {
                body.extend_from_slice(&dip.region_id.to_le_bytes());
                write_ip_addr(&mut body, dip.ip);
            }

            write_egress_policy(&mut body, &sb.egress_policy)?;

            body.extend_from_slice(&sb.rate_limits.bytes_per_sec.to_le_bytes());
            body.extend_from_slice(&sb.rate_limits.burst_bytes.to_le_bytes());
            body.extend_from_slice(&sb.rate_limits.packets_per_sec.to_le_bytes());
            body.extend_from_slice(&sb.rate_limits.burst_packets.to_le_bytes());

            write_bytes(&mut body, &sb.sealed_state_token, MAX_STATE_TOKEN_LEN)?;

            let has_shm = sb.shm_nic.is_some();
            if has_shm {
                shm_port_count += 1;
            }
            body.push(u8::from(has_shm));
        }

        write_location_entries(&mut body, &snap.location_entries)?;

        let envelope = seal_envelope(MSG_PHASE1_PREPARE, &body, self.policy_token_key())?;
        send_all_fds(sock, &envelope, tunnel_fd.as_slice())?;

        for sb in &snap.sandboxes {
            if let Some(port) = sb.shm_nic.as_deref()
                && let Some(shm) = port.as_shm_nic()
            {
                shm.send_handover_to_standby(sock)?;
            }
        }

        Ok(UpgradePrepareSummary {
            sandbox_count: snap.sandboxes.len(),
            shm_port_count,
            location_count: snap.location_entries.len(),
        })
    }

    /// **Phase 2 (active switch stopped):** Quiesce and retire this switch, flushing any pending
    /// GRO buckets, exporting each sandbox's final HMAC-sealed policy/DNS state, detaching every
    /// [`crate::SharedMemNicPort`] WITHOUT setting `STATE_CLOSED` on any shared ring, clearing this
    /// switch's sandbox table, and sending the HMAC-authenticated commit delta over `sock`.
    ///
    /// Callers MUST call [`Switch::stop`] and join the [`Switch::run`] thread before invoking
    /// this method so no concurrent forwarding races with ring detachment.
    pub fn commit_upgrade_handover(
        &self,
        sock: impl AsFd,
    ) -> Result<UpgradeCommitSummary, SwitchUpgradeError> {
        let sock = sock.as_fd();
        let snap = self.retire_for_upgrade_commit()?;
        if snap.sandboxes.len() > MAX_UPGRADE_SANDBOXES {
            return Err(SwitchUpgradeError::InvalidWire(
                "commit sandbox count exceeds upgrade bound",
            ));
        }

        let mut body = Vec::new();
        body.extend_from_slice(&(snap.sandboxes.len() as u32).to_le_bytes());

        let mut shm_port_count = 0usize;
        for sb in &snap.sandboxes {
            write_job_id(&mut body, sb.job_id);
            body.extend_from_slice(&sb.registration_gen.to_le_bytes());
            body.extend_from_slice(&sb.environment_id.to_le_bytes());
            write_mesh_set(&mut body, sb.mesh_ids);
            write_mesh_names(&mut body, sb.mesh_ids, &sb.mesh_names)?;
            body.extend_from_slice(&sb.remaining_lease_ms.to_le_bytes());
            write_bytes(&mut body, &sb.sealed_state_token, MAX_STATE_TOKEN_LEN)?;
            match sb.shm_cursors {
                Some((next_seq, drained_up_to)) => {
                    shm_port_count += 1;
                    body.push(1);
                    body.extend_from_slice(&next_seq.to_le_bytes());
                    body.extend_from_slice(&drained_up_to.to_le_bytes());
                }
                None => {
                    body.push(0);
                }
            }
        }

        write_location_entries(&mut body, &snap.location_entries)?;

        let envelope = seal_envelope(MSG_PHASE2_COMMIT, &body, self.policy_token_key())?;
        send_all_fds(sock, &envelope, &[])?;

        Ok(UpgradeCommitSummary {
            sandbox_count: snap.sandboxes.len(),
            shm_port_count,
            location_count: snap.location_entries.len(),
        })
    }
}
