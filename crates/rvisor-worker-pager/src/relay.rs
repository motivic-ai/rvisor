//! Worker-authenticated shared-volume call relay (M9 Package V8).
//!
//! Volume RPC calls from a sandbox travel over the sandbox's pager ring instead of the guest
//! network stack (so deny-all egress policies never sever volume access). The pager verifies
//! `volume_id` against the sandbox's worker-registered `volume_allowlist` and stamps the
//! authoritative `(job_id, tenant_id, placement_epoch)` from [`SandboxRegistration`] before
//! forwarding to the pluggable [`VolumeRelayBackend`].

use std::fmt;
use std::sync::Arc;

use rvisor_protocol::{JobId, PlacementEpoch, TenantId};

use crate::error::PagerError;
use crate::external::SandboxRegistration;

/// Pluggable backend forwarding authenticated shared-volume RPC payloads to `rvisor-infra-volume`.
pub trait VolumeRelayBackend: Send + Sync {
    /// Forward one volume RPC payload stamped with worker-authenticated sandbox identity.
    fn forward(
        &self,
        job_id: JobId,
        tenant_id: TenantId,
        epoch: PlacementEpoch,
        volume_id: u64,
        seq: u64,
        payload: &[u8],
    ) -> Result<Vec<u8>, PagerError>;
}

/// Authorizing wrapper around a [`VolumeRelayBackend`].
pub struct VolumeRelay {
    backend: Arc<dyn VolumeRelayBackend>,
}

impl fmt::Debug for VolumeRelay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VolumeRelay").finish_non_exhaustive()
    }
}

impl VolumeRelay {
    /// Construct a [`VolumeRelay`] delegating authorized calls to `backend`.
    pub fn new(backend: Arc<dyn VolumeRelayBackend>) -> Self {
        Self { backend }
    }

    /// Verify `volume_id` is in `reg.volume_allowlist`, stamp authoritative `(job_id, tenant_id,
    /// placement_epoch)`, and forward `payload`.
    pub fn forward_authorized(
        &self,
        reg: &SandboxRegistration,
        volume_id: u64,
        seq: u64,
        payload: &[u8],
    ) -> Result<Vec<u8>, PagerError> {
        if !reg.is_volume_allowed(volume_id) {
            return Err(PagerError::Unauthorized(format!(
                "sandbox {:?} (tenant {}) is not allowed to access volume {volume_id}",
                reg.job_id, reg.tenant_id
            )));
        }
        self.backend.forward(
            reg.job_id,
            reg.tenant_id,
            reg.placement_epoch,
            volume_id,
            seq,
            payload,
        )
    }
}
