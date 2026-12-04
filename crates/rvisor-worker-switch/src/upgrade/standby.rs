//! Standby switch side of two-phase live self-upgrade (Phase 1 receive + abort / Phase 2 commit).

use std::collections::{HashMap, HashSet};
use std::net::UdpSocket;
use std::os::fd::AsFd;
use std::sync::Arc;

use rvisor_protocol::JobId;
use rvisor_ring::{PeerCred, recv_all_fds};

use crate::dns::{AliasDirectory, UpstreamResolver};
use crate::location::{LocationEntry, LocationLookup, MeshNames, MeshSet};
use crate::shm_nic::{SharedMemNicPort, StandbySwitchShmNicPort};
use crate::switch::{
    EgressSink, ImportedSandboxState, MonotonicClock, SandboxRegistration, Switch, SwitchConfig,
    SwitchError,
};
use crate::tunnel::{TunnelTransport, UdpTunnelTransport};

use super::wire::{
    MAX_UPGRADE_PAYLOAD_BYTES, MSG_PHASE1_PREPARE, MSG_PHASE2_COMMIT, PreparedSandboxMeta,
    decode_commit_body, decode_prepare_body, open_envelope,
};
use super::{SwitchUpgradeError, UpgradePeerPolicy, verify_peer_cred};

struct PreparedSandbox {
    meta: PreparedSandboxMeta,
    standby_port: Option<StandbySwitchShmNicPort>,
}

struct SandboxImport {
    meta: PreparedSandboxMeta,
    port: StandbySwitchShmNicPort,
    cursors: (u64, u64),
    state: ImportedSandboxState,
    remaining_lease_ms: u64,
    environment_id: u32,
    mesh_ids: MeshSet,
    mesh_names: MeshNames,
}

impl SandboxImport {
    fn activate(
        self,
        switch: &Switch,
        lease_anchor: u64,
        activating: &mut ActivatingPorts,
    ) -> Result<(), SwitchUpgradeError> {
        let (next_seq, drained_up_to) = self.cursors;
        let port = Arc::new(self.port.commit(Some(next_seq), Some(drained_up_to))?);
        activating.0.push(Arc::clone(&port));
        let meta = self.meta;
        let registered = switch.register_sandbox(SandboxRegistration {
            job_id: meta.job_id,
            tenant_id: meta.tenant_id,
            network_id: meta.network_id,
            epoch: meta.epoch,
            lease_deadline_ms: lease_anchor.saturating_add(self.remaining_lease_ms),
            egress_blocks: meta.egress_blocks,
            dedicated_ingress_ips: meta.dedicated_ingress_ips,
            egress_policy: meta.egress_policy,
            rate_limits: meta.rate_limits,
            nic: port,
            imported_state: Some(self.state),
        });
        if let Err(error) = registered {
            let port = activating.0.pop().unwrap();
            let _ = port.detach_for_handover();
            return Err(error.into());
        }
        switch.set_imported_mesh_memberships(
            meta.job_id,
            self.environment_id,
            self.mesh_ids,
            self.mesh_names,
        );
        Ok(())
    }
}

enum CommitCandidate {
    Ready(Box<SandboxImport>),
    LeftOut(LeftOutJob),
}

// Hold a reference even when registration consumes the NIC and then fails.
#[derive(Default)]
struct ActivatingPorts(Vec<Arc<SharedMemNicPort>>);

impl Drop for ActivatingPorts {
    fn drop(&mut self) {
        for port in &self.0 {
            let _ = port.detach_for_handover();
        }
    }
}

/// The live switch and the jobs left out of the import.
pub struct ImportedSwitch {
    pub switch: Switch,
    pub left_out: Vec<LeftOutJob>,
}

/// A committed job omitted from the live switch, with its rings left open.
///
/// Includes jobs whose NIC activation or registration failed, jobs registered on the active
/// switch after the prepare ([`SwitchUpgradeError::SandboxMismatch`]), and jobs registered
/// again after the prepare ([`SwitchUpgradeError::RegistrationSuperseded`]).
#[derive(Debug)]
pub struct LeftOutJob {
    pub job_id: JobId,
    pub error: SwitchUpgradeError,
}

/// A sample of the standby clock taken before the active switch snapshots the commit.
pub struct ImportAnchor(u64);

/// Read-only standby switch prepared to take over all live sandboxes from a running [`Switch`].
///
/// Dropping a [`StandbySwitch`] or calling [`StandbySwitch::abort`] before
/// [`StandbySwitch::commit_from_peer`] releases all cloned descriptors with **ZERO shared-memory
/// writes** and leaves the active switch and every running warden completely untouched.
pub struct StandbySwitch {
    config: SwitchConfig,
    transport: Arc<dyn TunnelTransport>,
    locations: Arc<dyn LocationLookup>,
    aliases: Arc<dyn AliasDirectory>,
    upstream_dns: Arc<dyn UpstreamResolver>,
    clock: Arc<dyn MonotonicClock>,
    egress_sink: Option<Arc<dyn EgressSink>>,
    peer_policy: UpgradePeerPolicy,
    peer_cred: PeerCred,
    sandboxes: Vec<PreparedSandbox>,
    location_entries: Vec<(LocationEntry, u64)>,
}

impl StandbySwitch {
    /// **Phase 1 (standby receiver):** Authenticate the peer via `SO_PEERCRED`
    /// ([`UpgradePeerPolicy::SameUid`]), verify and parse the Phase 1 prepare bundle, and attach
    /// every [`StandbySwitchShmNicPort`] in read-only mode.
    #[allow(clippy::too_many_arguments)]
    pub fn recv_upgrade_prepare(
        config: SwitchConfig,
        transport: Arc<dyn TunnelTransport>,
        locations: Arc<dyn LocationLookup>,
        aliases: Arc<dyn AliasDirectory>,
        upstream_dns: Arc<dyn UpstreamResolver>,
        clock: Arc<dyn MonotonicClock>,
        egress_sink: Option<Arc<dyn EgressSink>>,
        sock: impl AsFd,
        spin_iters: u32,
    ) -> Result<Self, SwitchUpgradeError> {
        Self::recv_upgrade_prepare_with_policy(
            config,
            transport,
            locations,
            aliases,
            upstream_dns,
            clock,
            egress_sink,
            UpgradePeerPolicy::SameUid,
            sock,
            spin_iters,
        )
    }

    /// Same as [`Self::recv_upgrade_prepare`] with an explicit [`UpgradePeerPolicy`].
    #[allow(clippy::too_many_arguments)]
    pub fn recv_upgrade_prepare_with_policy(
        config: SwitchConfig,
        transport: Arc<dyn TunnelTransport>,
        locations: Arc<dyn LocationLookup>,
        aliases: Arc<dyn AliasDirectory>,
        upstream_dns: Arc<dyn UpstreamResolver>,
        clock: Arc<dyn MonotonicClock>,
        egress_sink: Option<Arc<dyn EgressSink>>,
        peer_policy: UpgradePeerPolicy,
        sock: impl AsFd,
        spin_iters: u32,
    ) -> Result<Self, SwitchUpgradeError> {
        Self::recv_upgrade_prepare_inner(
            config,
            Some(transport),
            locations,
            aliases,
            upstream_dns,
            clock,
            egress_sink,
            peer_policy,
            sock,
            spin_iters,
        )
    }

    /// **Phase 1 (standby receiver, inheriting the active switch's tunnel socket):** Same as
    /// [`Self::recv_upgrade_prepare`], except the standby builds its [`UdpTunnelTransport`] from
    /// the UDP socket descriptor carried with the prepare message rather than taking a
    /// caller-supplied transport.
    ///
    /// Between prepare and commit only the active switch reads the shared tunnel socket; the
    /// standby holds the descriptor without polling or reading it until [`Self::commit_from_peer`]
    /// constructs the live [`Switch`] after the active switch has stopped reading.
    #[allow(clippy::too_many_arguments)]
    pub fn recv_upgrade_prepare_inheriting_tunnel(
        config: SwitchConfig,
        locations: Arc<dyn LocationLookup>,
        aliases: Arc<dyn AliasDirectory>,
        upstream_dns: Arc<dyn UpstreamResolver>,
        clock: Arc<dyn MonotonicClock>,
        egress_sink: Option<Arc<dyn EgressSink>>,
        sock: impl AsFd,
        spin_iters: u32,
    ) -> Result<Self, SwitchUpgradeError> {
        Self::recv_upgrade_prepare_inner(
            config,
            None,
            locations,
            aliases,
            upstream_dns,
            clock,
            egress_sink,
            UpgradePeerPolicy::SameUid,
            sock,
            spin_iters,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn recv_upgrade_prepare_inner(
        config: SwitchConfig,
        supplied_transport: Option<Arc<dyn TunnelTransport>>,
        locations: Arc<dyn LocationLookup>,
        aliases: Arc<dyn AliasDirectory>,
        upstream_dns: Arc<dyn UpstreamResolver>,
        clock: Arc<dyn MonotonicClock>,
        egress_sink: Option<Arc<dyn EgressSink>>,
        peer_policy: UpgradePeerPolicy,
        sock: impl AsFd,
        spin_iters: u32,
    ) -> Result<Self, SwitchUpgradeError> {
        let sock = sock.as_fd();
        let cred = verify_peer_cred(sock, peer_policy)?;

        let (wire, fds) = recv_all_fds(sock, MAX_UPGRADE_PAYLOAD_BYTES, 1)?;
        let mut fds = fds.into_iter();
        let tunnel_fd = fds.next();
        if fds.next().is_some() {
            return Err(SwitchUpgradeError::InvalidWire(
                "unexpected file descriptors on Phase 1 prepare manifest",
            ));
        }

        let body = open_envelope(&wire, MSG_PHASE1_PREPARE, &config.policy_token_key)?;
        let decoded = decode_prepare_body(body, &config.policy_token_key)?;

        match (decoded.has_tunnel_socket, tunnel_fd.is_some()) {
            (true, false) => {
                return Err(SwitchUpgradeError::InvalidWire(
                    "prepare manifest sets tunnel socket flag without a file descriptor",
                ));
            }
            (false, true) => {
                return Err(SwitchUpgradeError::InvalidWire(
                    "unexpected file descriptor on prepare manifest without tunnel socket flag",
                ));
            }
            _ => {}
        }

        let transport: Arc<dyn TunnelTransport> = match (supplied_transport, tunnel_fd) {
            (Some(transport), fd) => {
                drop(fd);
                transport
            }
            (None, Some(fd)) => {
                let inherited = UdpTunnelTransport::from_socket(UdpSocket::from(fd))
                    .map_err(|e| SwitchUpgradeError::Switch(SwitchError::Tunnel(e)))?;
                Arc::new(inherited)
            }
            (None, None) => {
                return Err(SwitchUpgradeError::InvalidWire(
                    "prepare manifest did not carry a tunnel socket to inherit",
                ));
            }
        };

        config.validate_tunnel_addr(transport.local_addr())?;

        let mut sandboxes = Vec::with_capacity(decoded.sandboxes.len());
        for meta in decoded.sandboxes {
            let standby_port = if meta.has_shm_nic {
                Some(SharedMemNicPort::attach_standby_from_peer(
                    sock, spin_iters,
                )?)
            } else {
                None
            };
            sandboxes.push(PreparedSandbox { meta, standby_port });
        }

        Ok(Self {
            config,
            transport,
            locations,
            aliases,
            upstream_dns,
            clock,
            egress_sink,
            peer_policy,
            peer_cred: cred,
            sandboxes,
            location_entries: decoded.location_entries,
        })
    }

    /// Number of sandboxes prepared for takeover.
    pub fn sandbox_count(&self) -> usize {
        self.sandboxes.len()
    }

    /// Home network ID recorded for each sandbox in the prepare bundle.
    pub fn prepared_home_networks(&self) -> impl Iterator<Item = (JobId, u64)> + '_ {
        self.sandboxes
            .iter()
            .map(|sandbox| (sandbox.meta.job_id, sandbox.meta.network_id))
    }

    /// Number of [`StandbySwitchShmNicPort`]s attached in read-only standby mode.
    pub fn shm_port_count(&self) -> usize {
        self.sandboxes
            .iter()
            .filter(|s| s.standby_port.is_some())
            .count()
    }

    /// Number of cached location entries prepared for takeover.
    pub fn location_count(&self) -> usize {
        self.location_entries.len()
    }

    /// Kernel-authenticated peer credentials observed on the upgrade socket.
    pub const fn peer_cred(&self) -> PeerCred {
        self.peer_cred
    }

    /// Abort the prepared upgrade and release all standby mappings with **ZERO shared-memory
    /// writes**, leaving the active switch completely untouched.
    pub fn abort(self) {
        drop(self);
    }

    /// Sample this standby's clock before telling the active switch to commit. The sample
    /// precedes the sender's snapshot, so imported lease, allowance, and location-cache
    /// deadlines fall at or before their deadlines on the sender, to the clocks' millisecond
    /// precision.
    pub fn import_anchor(&self) -> ImportAnchor {
        ImportAnchor(self.clock.now_ms())
    }

    /// Authenticate the commit and validate every retained job's final token before activating
    /// any port. A malformed commit (including duplicate job IDs or mismatched NIC shape) or an
    /// invalid final token fails the whole import with every ring left open.
    ///
    /// Otherwise, import each prepared job independently. A job registered after the prepare
    /// ([`SwitchUpgradeError::SandboxMismatch`]), registered again after the prepare
    /// ([`SwitchUpgradeError::RegistrationSuperseded`]), or failing port activation is left out
    /// on its own with its error in [`ImportedSwitch::left_out`] (in commit order) and its rings
    /// left open. Even if every job is left out, return `Ok` with the live switch and each
    /// omitted job's error.
    ///
    /// Pass this standby's [`Self::import_anchor`] taken before telling the active switch
    /// to commit. Using that pre-snapshot sample for every lease, allowance, and
    /// location-cache entry makes each imported deadline equal to or earlier than the
    /// sender's, to millisecond precision. Process-relative clocks can round on different
    /// millisecond boundaries.
    pub fn commit_from_peer(
        self,
        sock: impl AsFd,
        anchor: ImportAnchor,
    ) -> Result<ImportedSwitch, SwitchUpgradeError> {
        let sock = sock.as_fd();
        let _ = verify_peer_cred(sock, self.peer_policy)?;

        let (wire, extra_fds) = recv_all_fds(sock, MAX_UPGRADE_PAYLOAD_BYTES, 0)?;
        if !extra_fds.is_empty() {
            return Err(SwitchUpgradeError::InvalidWire(
                "unexpected file descriptors on Phase 2 commit delta",
            ));
        }

        let body = open_envelope(&wire, MSG_PHASE2_COMMIT, &self.config.policy_token_key)?;
        let mut commit = decode_commit_body(body)?;

        let mut prepared_by_id: HashMap<JobId, PreparedSandbox> = self
            .sandboxes
            .into_iter()
            .map(|sb| (sb.meta.job_id, sb))
            .collect();

        // Validate every retained job's final token before constructing the switch or activating
        // any port. Jobs added or re-registered after the prepare are recorded as per-job
        // omissions in commit order.
        let mut candidates = Vec::with_capacity(commit.sandboxes.len());
        for delta in commit.sandboxes {
            let Some(prepared) = prepared_by_id.remove(&delta.job_id) else {
                candidates.push(CommitCandidate::LeftOut(LeftOutJob {
                    job_id: delta.job_id,
                    error: SwitchUpgradeError::SandboxMismatch(delta.job_id),
                }));
                continue;
            };
            // The prepared NIC and metadata belong to one registration only.
            if prepared.meta.registration_gen != delta.registration_gen {
                drop(prepared);
                candidates.push(CommitCandidate::LeftOut(LeftOutJob {
                    job_id: delta.job_id,
                    error: SwitchUpgradeError::RegistrationSuperseded(delta.job_id),
                }));
                continue;
            }
            let (port, cursors) = match (prepared.standby_port, delta.shm_cursors) {
                (Some(port), Some(cursors)) => (port, cursors),
                (None, None) => {
                    return Err(SwitchUpgradeError::InvalidWire(
                        "non-SHM NicPort cannot be committed across switch self-upgrade",
                    ));
                }
                _ => {
                    return Err(SwitchUpgradeError::InvalidWire(
                        "commit NIC shape does not match prepared sandbox",
                    ));
                }
            };
            let meta = prepared.meta;
            let state = ImportedSandboxState::WorkerHeld(
                meta.egress_policy
                    .unseal_state(
                        &delta.sealed_state_token,
                        meta.job_id,
                        meta.network_id,
                        &self.config.policy_token_key,
                        anchor.0,
                    )
                    .map_err(SwitchError::InvalidStateToken)?,
            );
            candidates.push(CommitCandidate::Ready(Box::new(SandboxImport {
                meta,
                port,
                cursors,
                state,
                remaining_lease_ms: delta.remaining_lease_ms,
                environment_id: delta.environment_id,
                // decode_commit_body already validated the IDs and aligned names.
                mesh_ids: delta.mesh_ids,
                mesh_names: delta.mesh_names,
            })));
        }

        let switch = Switch::new(
            self.config,
            self.transport,
            self.locations,
            self.aliases,
            self.upstream_dns,
            self.clock,
            self.egress_sink,
        )?;

        let mut activating = ActivatingPorts::default();
        let mut left_out = Vec::new();
        for candidate in candidates {
            match candidate {
                CommitCandidate::Ready(import) => {
                    let job_id = import.meta.job_id;
                    if let Err(error) = import.activate(&switch, anchor.0, &mut activating) {
                        left_out.push(LeftOutJob { job_id, error });
                    }
                }
                CommitCandidate::LeftOut(job) => left_out.push(job),
            }
        }
        if !left_out.is_empty() && !commit.location_entries.is_empty() {
            // A fresh cache entry may predate a local registration of the same job.
            let omitted: HashSet<_> = left_out.iter().map(|job| job.job_id).collect();
            commit
                .location_entries
                .retain(|(entry, _)| !omitted.contains(&entry.job_id));
        }
        switch.install_upgraded_location_entries(&commit.location_entries, anchor.0);
        activating.0.clear();
        Ok(ImportedSwitch { switch, left_out })
    }
}
